"""Make the notification-area icon from the BouBou logo: the white around the toucan becomes
transparent, the toucan keeps its white body and gets a thin light rim so its dark outline still
reads on a dark taskbar, and each size is a PNG inside one .ico.

    python -I desktop/windows/icon.py assets/boubou-logo.png desktop/windows/boubou.ico
"""

import struct
import sys
import zlib
from collections import deque

SIZES = (16, 20, 24, 32, 40, 48, 64)


def read_png(path):
    data = open(path, "rb").read()
    assert data[:8] == b"\x89PNG\r\n\x1a\n"
    at, idat, width = 8, b"", None
    while at < len(data):
        (length,) = struct.unpack(">I", data[at:at + 4])
        kind, body = data[at + 4:at + 8], data[at + 8:at + 8 + length]
        at += 12 + length
        if kind == b"IHDR":
            width, height, depth, color, _, _, interlace = struct.unpack(">IIBBBBB", body)
            assert (depth, color, interlace) == (8, 6, 0), "8-bit RGBA, not interlaced"
        elif kind == b"IDAT":
            idat += body
    raw, stride = zlib.decompress(idat), width * 4
    rows, previous = [], bytearray(stride)
    for y in range(height):
        kind, line = raw[y * (stride + 1)], bytearray(raw[y * (stride + 1) + 1:(y + 1) * (stride + 1)])
        for x in range(stride):
            a = line[x - 4] if x >= 4 else 0
            b = previous[x]
            c = previous[x - 4] if x >= 4 else 0
            if kind == 1:
                line[x] = (line[x] + a) & 255
            elif kind == 2:
                line[x] = (line[x] + b) & 255
            elif kind == 3:
                line[x] = (line[x] + (a + b) // 2) & 255
            elif kind == 4:
                p = a + b - c
                pa, pb, pc = abs(p - a), abs(p - b), abs(p - c)
                line[x] = (line[x] + (a if pa <= pb and pa <= pc else b if pb <= pc else c)) & 255
        rows.append(line)
        previous = line
    return width, height, rows


def cut_out(width, height, rows):
    """Premultiplied RGBA floats with the background around the toucan removed."""
    light = lambda x, y: min(rows[y][4 * x:4 * x + 3]) >= 230
    outside = [[False] * width for _ in range(height)]
    # The logo crops the body at the bottom edge, so the white inside it reaches that edge too.
    # Only the top and sides start from the background.
    queue = deque((x, 0) for x in range(width))
    queue.extend((x, y) for y in range(height) for x in (0, width - 1))
    while queue:
        x, y = queue.popleft()
        if 0 <= x < width and 0 <= y < height and not outside[y][x] and light(x, y):
            outside[y][x] = True
            queue.extend(((x + 1, y), (x - 1, y), (x, y + 1), (x, y - 1)))
    pixels = []
    for y in range(height):
        row = []
        for x in range(width):
            r, g, b, a = (v / 255 for v in rows[y][4 * x:4 * x + 4])
            if outside[y][x]:
                row.append((0.0, 0.0, 0.0, 0.0))
                continue
            near = any(outside[y + dy][x + dx] for dx, dy in ((1, 0), (-1, 0), (0, 1), (0, -1))
                       if 0 <= x + dx < width and 0 <= y + dy < height)
            if near and abs(r - g) < 0.08 and abs(g - b) < 0.08:
                # An antialiased edge between the dark outline and the white around it.
                ink = 0x15 / 255
                cover = max(0.0, min(1.0, (1 - r) / (1 - ink)))
                row.append((ink * cover, ink * cover, ink * cover, cover))
            else:
                row.append((r * a, g * a, b * a, a))
        pixels.append(row)
    return pixels


def shrink(pixels, size):
    """Area-average premultiplied pixels into a size x size straight-alpha RGBA image."""
    height, width = len(pixels), len(pixels[0])
    out = bytearray()
    for oy in range(size):
        y0, y1 = oy * height / size, (oy + 1) * height / size
        for ox in range(size):
            x0, x1 = ox * width / size, (ox + 1) * width / size
            total, sums = 0.0, [0.0] * 4
            for y in range(int(y0), min(height, int(y1 + 0.999999))):
                wy = min(y + 1, y1) - max(y, y0)
                for x in range(int(x0), min(width, int(x1 + 0.999999))):
                    w = wy * (min(x + 1, x1) - max(x, x0))
                    p = pixels[y][x]
                    for i in range(4):
                        sums[i] += w * p[i]
                    total += w
            r, g, b, a = (s / total for s in sums)
            if a > 0:
                r, g, b = r / a, g / a, b / a
            out += bytes(round(max(0.0, min(1.0, v)) * 255) for v in (r, g, b, a))
    return out


def rim(size, rgba, light=(255, 255, 255), strength=0.9):
    """Lay the image over a one-pixel light rim that follows its silhouette."""
    alpha = lambda x, y: rgba[4 * (y * size + x) + 3] / 255 if 0 <= x < size and 0 <= y < size else 0.0
    out = bytearray()
    for y in range(size):
        for x in range(size):
            under = strength * max(alpha(x + dx, y + dy) for dx in (-1, 0, 1) for dy in (-1, 0, 1))
            r, g, b, a = rgba[4 * (y * size + x):4 * (y * size + x) + 4]
            a /= 255
            total = a + under * (1 - a)
            if total == 0:
                out += bytes(4)
                continue
            mix = lambda top, bottom: (top * a + bottom * under * (1 - a)) / total
            out += bytes(round(mix(c, k)) for c, k in zip((r, g, b), light)) + bytes([round(total * 255)])
    return out


def write_png(size, rgba):
    chunk = lambda kind, body: (struct.pack(">I", len(body)) + kind + body
                                + struct.pack(">I", zlib.crc32(kind + body) & 0xFFFFFFFF))
    raw = b"".join(b"\0" + rgba[y * size * 4:(y + 1) * size * 4] for y in range(size))
    return (b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", size, size, 8, 6, 0, 0, 0))
            + chunk(b"IDAT", zlib.compress(raw, 9)) + chunk(b"IEND", b""))


def main():
    source, target = sys.argv[1], sys.argv[2]
    pixels = cut_out(*read_png(source))
    images = [(size, write_png(size, rim(size, shrink(pixels, size)))) for size in SIZES]
    header = struct.pack("<HHH", 0, 1, len(images))
    offset, entries, bodies = 6 + 16 * len(images), b"", b""
    for size, png in images:
        entries += struct.pack("<BBBBHHII", size % 256, size % 256, 0, 0, 1, 32, len(png), offset)
        offset += len(png)
        bodies += png
    open(target, "wb").write(header + entries + bodies)


if __name__ == "__main__":
    main()
