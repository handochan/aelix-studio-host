"""Shared libraries that a built host binary asks the operating system for.

A library that only the build machine has, such as a Homebrew copy that a build
script found through pkg-config, does not show in the smoke: it runs on the same
machine. Without that library the host does not start at all. So every release
binary may only name libraries that `systemLibraries` in policy.json lists for
its target. An entry that ends with a slash stands for everything below that
directory; any other entry is an exact name (Windows ignores the case).

Only the file is read, so every target can be checked on every machine.
"""
import struct

# Load commands that name a library: LOAD, WEAK, REEXPORT, LAZY and UPWARD.
MACHO_LIBRARIES = (0xC, 0x80000018, 0x8000001F, 0x20, 0x80000023)
MACHO_RPATH = 0x8000001C


def _text(raw, offset):
    end = raw.find(b'\0', offset)
    if offset <= 0 or end < 0:
        raise ValueError('Invalid string in the binary')
    return raw[offset:end].decode('utf-8')


def macho(raw):
    if len(raw) < 32 or struct.unpack_from('<I', raw)[0] != 0xFEEDFACF:
        raise ValueError('Expected a thin 64-bit Mach-O binary')
    names, offset = [], 32
    for _ in range(struct.unpack_from('<I', raw, 16)[0]):
        command, size = struct.unpack_from('<II', raw, offset)
        if size < 8:
            raise ValueError('Invalid Mach-O command')
        if command in MACHO_LIBRARIES or command == MACHO_RPATH:
            name = _text(raw, offset + struct.unpack_from('<I', raw, offset + 8)[0])
            names.append('search path ' + name if command == MACHO_RPATH else name)
        offset += size
    return names


def elf(raw):
    if raw[:6] != b'\x7fELF\x02\x01':
        raise ValueError('Expected a 64-bit little-endian ELF binary')
    table, = struct.unpack_from('<Q', raw, 32)
    size, count = struct.unpack_from('<HH', raw, 54)
    segments = [struct.unpack_from('<IIQQQQ', raw, table + index * size) for index in range(count)]
    dynamic = [entry for entry in segments if entry[0] == 2]
    if len(dynamic) != 1:
        raise ValueError('Expected one dynamic section')
    tags, offset = [], dynamic[0][2]
    while offset < dynamic[0][2] + dynamic[0][5]:
        tag, value = struct.unpack_from('<QQ', raw, offset)
        if tag == 0:
            break
        tags.append((tag, value))
        offset += 16
    address = dict(tags)[5]  # DT_STRTAB
    strings = next(at + address - virtual for kind, _, at, virtual, _, length in segments
                   if kind == 1 and virtual <= address < virtual + length)
    names = [_text(raw, strings + value) for tag, value in tags if tag == 1]  # DT_NEEDED
    return names + ['search path ' + _text(raw, strings + value) for tag, value in tags if tag in (15, 29)]


def pe(raw):
    header = struct.unpack_from('<I', raw, 60)[0] if raw[:2] == b'MZ' else 0
    if raw[header:header + 4] != b'PE\0\0' or struct.unpack_from('<H', raw, header + 24)[0] != 0x20B:
        raise ValueError('Expected a 64-bit PE binary')
    section_count, optional_size = struct.unpack_from('<H12xH', raw, header + 6)
    table = header + 24 + optional_size
    sections = [struct.unpack_from('<IIII', raw, table + index * 40 + 8) for index in range(section_count)]

    def at(address):
        for virtual_size, virtual, raw_size, pointer in sections:
            if virtual <= address < virtual + max(virtual_size, raw_size):
                return pointer + address - virtual
        raise ValueError('Address outside the sections of the binary')

    names = []
    # Data directories 1 (imports) and 13 (delay-loaded imports): entry size and position of the name.
    for directory, size, name_at in ((1, 20, 12), (13, 32, 4)):
        address, = struct.unpack_from('<I', raw, header + 24 + 112 + directory * 8)
        offset = at(address) if address else None
        while offset is not None:
            name = struct.unpack_from('<I', raw, offset + name_at)[0]
            if name == 0:
                break
            names.append(_text(raw, at(name)))
            offset += size
    return names


def linked(raw, target):
    names = {'darwin': macho, 'linux': elf, 'win32': pe}[target.split('-')[0]](raw)
    if not names:
        raise ValueError(target + ': the binary names no system library')
    return sorted(set(names))


def check(names, target, spec):
    """Refuse every library that the policy does not list for this target."""
    fold = str.lower if target.startswith('win32-') else str
    allowed = [fold(entry) for entry in spec['systemLibraries']]
    unknown = [name for name in names if not any(
        fold(name).startswith(entry) and '/..' not in name if entry.endswith('/') else fold(name) == entry
        for entry in allowed)]
    if unknown:
        raise ValueError(target + ': the binary needs libraries that ' + target.split('-')[0]
                         + ' does not provide: ' + ', '.join(unknown))
    return names
