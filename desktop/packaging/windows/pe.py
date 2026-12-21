"""Read PE image identity by content, not filename. Certificate presence is not trust."""

import struct

AMD64 = 0x8664


def inspect(file, size, *, authenticode=False):
    """Return (COFF machine, certificate table present), or None for non-PE data."""
    def read(offset, length):
        if offset < 0 or offset + length > size:
            raise ValueError("PE range outside image")
        file.seek(offset)
        data = file.read(length)
        if len(data) != length:
            raise ValueError("Truncated PE image")
        return data

    def uint(offset):
        return struct.unpack("<I", read(offset, 4))[0]

    if read(0, min(size, 2)) != b"MZ":
        return None
    header = uint(0x3C)
    if header < 64 or read(header, 4) != b"PE\0\0":
        raise ValueError("Invalid PE signature offset")
    machine, sections, _, _, _, optional_size, flags = struct.unpack("<HHIIIHH", read(header + 4, 20))
    if not machine or not 1 <= sections <= 96 or not flags & 2:
        raise ValueError("Invalid PE COFF image header")

    optional = header + 24
    magic, = struct.unpack("<H", read(optional, 2))
    directories = {0x10B: 96, 0x20B: 112}.get(magic)
    expected_magic = {0x14C: 0x10B, AMD64: 0x20B, 0xAA64: 0x20B}.get(machine, magic)
    if directories is None or optional_size < directories or magic != expected_magic:
        raise ValueError("Invalid PE optional header")
    count = uint(optional + directories - 4)
    table_start = optional + optional_size
    image_end = uint(optional + 60)  # SizeOfHeaders
    if count > (optional_size - directories) // 8 or not table_start + 40 * sections <= image_end <= size:
        raise ValueError("Invalid PE header ranges")

    headers_end = image_end
    for raw_size, raw_offset in struct.iter_unpack("<16xII16x", read(table_start, 40 * sections)):
        if raw_size:
            if not headers_end <= raw_offset <= size - raw_size:
                raise ValueError("Invalid PE section range")
            image_end = max(image_end, raw_offset + raw_size)

    if count < 5:
        return machine, False
    offset, length = struct.unpack("<II", read(optional + directories + 4 * 8, 8))
    if not (offset or length):
        return machine, False
    if offset % 8 or length % 8 or not image_end <= offset <= size - length or length < 8:
        raise ValueError("Invalid PE certificate table range")

    # WinTrust selects nested signatures within the PKCS#7 record, not arbitrary
    # WIN_CERTIFICATE records. The verifier rejects ambiguous outer framing.
    if authenticode:
        entry_size, revision, kind = struct.unpack("<IHH", read(offset, 8))
        if entry_size <= 8 or ((entry_size + 7) & ~7) != length or (revision, kind) != (0x0200, 2):
            raise ValueError("Expected one Authenticode WIN_CERTIFICATE record")
        return machine, True

    # Check WIN_CERTIFICATE framing without reading or interpreting certificate data.
    end = offset + length
    for _ in range(256):
        entry_size = uint(offset)
        if entry_size <= 8 or entry_size > end - offset:
            raise ValueError("Invalid PE certificate entry range")
        offset += (entry_size + 7) & ~7
        if offset == end:
            return machine, True
    raise ValueError("Too many PE certificate entries")
