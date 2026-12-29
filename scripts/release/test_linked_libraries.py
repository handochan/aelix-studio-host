"""Tests of the check that a release binary needs nothing but system libraries."""
import json
from pathlib import Path
import struct
import sys
import unittest

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import linked_libraries  # noqa: E402

POLICY = json.loads((HERE / 'policy.json').read_text())
HOMEBREW = '/usr/local/opt/libgit2/lib/libgit2.1.9.dylib'


def macho(names, rpath=None):
    commands = [(0xC, 24, name) for name in names] + ([(0x8000001C, 12, rpath)] if rpath else [])
    body = b''
    for command, start, name in commands:
        text = name.encode() + b'\0'
        text += b'\0' * (-(start + len(text)) % 8)
        body += struct.pack('<III', command, start + len(text), start).ljust(start, b'\0') + text
    return struct.pack('<IIIIIIII', 0xFEEDFACF, 0x01000007, 3, 2, len(commands), len(body), 0, 0) + body


def elf(names, runpath=None):
    strings, tags = b'\0', []
    for tag, name in [(1, name) for name in names] + ([(29, runpath)] if runpath else []):
        tags.append((tag, len(strings)))
        strings += name.encode() + b'\0'
    base, dynamic = 0x10000, 64 + 2 * 56
    size = (len(tags) + 2) * 16
    tags += [(5, base + dynamic + size), (0, 0)]
    header = (b'\x7fELF\x02\x01\x01'.ljust(16, b'\0')
              + struct.pack('<HHIQQQIHHHHHH', 3, 62, 1, 0, 64, 0, 0, 64, 56, 2, 0, 0, 0))
    total = dynamic + size + len(strings)
    segments = (struct.pack('<IIQQQQQQ', 1, 4, 0, base, base, total, total, 4096)
                + struct.pack('<IIQQQQQQ', 2, 4, dynamic, base + dynamic, base + dynamic, size, size, 8))
    return header + segments + b''.join(struct.pack('<QQ', *tag) for tag in tags) + strings


def pe(names, delayed=()):
    section, pointer = 0x1000, 0x200
    imports, delays = (len(names) + 1) * 20, (len(delayed) + 1) * 32
    texts, body, late = b'', b'', b''
    for group, name in [(0, name) for name in names] + [(1, name) for name in delayed]:
        address = section + imports + delays + len(texts)
        texts += name.encode() + b'\0'
        if group:
            late += struct.pack('<II', 1, address).ljust(32, b'\0')
        else:
            body += struct.pack('<IIII', 1, 0, 0, address).ljust(20, b'\0')
    data = body + b'\0' * 20 + late + b'\0' * 32 + texts
    directories = [(0, 0)] * 16
    directories[1], directories[13] = (section, imports), (section + imports if delayed else 0, delays)
    optional = struct.pack('<H', 0x20B).ljust(112, b'\0') + b''.join(struct.pack('<II', *entry) for entry in directories)
    header = (b'MZ'.ljust(60, b'\0') + struct.pack('<I', 64) + b'PE\0\0'
              + struct.pack('<HHIIIHH', 0x8664, 1, 0, 0, 0, len(optional), 0x22) + optional
              + b'.rdata\0\0' + struct.pack('<IIII', len(data), section, len(data), pointer).ljust(32, b'\0'))
    return header.ljust(pointer, b'\0') + data


def binary_for(target, extra=()):
    """A small binary of this target that needs two system libraries and `extra`."""
    if target.startswith('darwin-'):
        return macho(['/usr/lib/libSystem.B.dylib', '/System/Library/Frameworks/Security.framework/Versions/A/Security',
                      *extra])
    if target.startswith('linux-'):
        return elf(['libc.so.6', 'libz.so.1', *extra])
    return pe(['KERNEL32.dll', 'ntdll.dll', *extra])


class LinkedLibrariesTests(unittest.TestCase):
    def check(self, target, raw):
        return linked_libraries.check(linked_libraries.linked(raw, target), target, POLICY['targets'][target])

    def test_every_target_lists_its_system_libraries(self):
        for target, spec in POLICY['targets'].items():
            with self.subTest(target):
                self.assertTrue(spec['systemLibraries'])
                self.assertEqual(len(self.check(target, binary_for(target))), 2)

    def test_refuses_a_library_of_the_build_machine(self):
        for target, name in (('darwin-x64', HOMEBREW), ('darwin-arm64', '/opt/homebrew/opt/libgit2/lib/libgit2.1.9.dylib'),
                             ('darwin-arm64', '@rpath/libgit2.1.9.dylib'), ('darwin-x64', '/usr/lib/../local/lib/a.dylib'),
                             ('linux-x64', 'libgit2.so.1.9'), ('linux-arm64', 'libssl.so.3'),
                             ('linux-x64', 'libc.so.6.1'), ('win32-x64', 'VCRUNTIME140.dll')):
            with self.subTest(target + ' ' + name), self.assertRaisesRegex(ValueError, target + '.*' + name[:12]):
                self.check(target, binary_for(target, [name]))

    def test_refuses_a_search_path(self):
        for target, raw in (('darwin-x64', macho(['/usr/lib/libSystem.B.dylib'], '/usr/local/lib')),
                            ('linux-x64', elf(['libc.so.6'], '/home/runner/lib'))):
            with self.subTest(target), self.assertRaisesRegex(ValueError, 'search path /'):
                self.check(target, raw)

    def test_reads_delay_loaded_windows_libraries(self):
        raw = pe(['KERNEL32.dll'], ['git2.dll'])
        self.assertEqual(linked_libraries.linked(raw, 'win32-x64'), ['KERNEL32.dll', 'git2.dll'])
        with self.assertRaisesRegex(ValueError, 'git2.dll'):
            self.check('win32-x64', raw)

    def test_refuses_a_file_that_is_no_binary_of_the_target(self):
        for target in POLICY['targets']:
            for raw in (b'', b'host' * 40, binary_for('linux-x64' if target.startswith('win32-') else 'win32-x64')):
                with self.subTest(target), self.assertRaises(ValueError):
                    linked_libraries.linked(raw, target)

    def test_the_host_always_uses_the_bundled_libgit2(self):
        lines = (HERE.parents[1] / 'Cargo.toml').read_text(encoding='utf-8').splitlines()
        git2, = [line for line in lines if line.startswith('git2 = ')]
        self.assertIn('"vendored-libgit2"', git2)


if __name__ == '__main__':
    unittest.main()
