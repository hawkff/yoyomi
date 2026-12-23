#!/usr/bin/env python3
"""Writes the generated test comics in testdata/: nested.cbz, nested.cb7,
nested.cbt and webtoon.cbz, and the AVIF and JPEG XL pictures in
testdata/pictures/.

Run it from the repository root after changing it, and commit the outputs.
The 7z archive needs the 7z command, the AVIF files avifenc and the JPEG XL
files cjxl. The RAR and DOC fixtures are stored as files, because no free
tool writes RAR.
"""

import io
import pathlib
import struct
import subprocess
import tarfile
import tempfile
import zipfile
import zlib

OUT = pathlib.Path(__file__).resolve().parent


def chunk(kind, data):
    return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data))


def png(width, height, pixel, color_type=2, depth=8, extra=b""):
    """A PNG; pixel(x, y) returns the samples of one pixel, (r, g, b) for the
    default 8-bit RGB. `extra` holds chunks for before the image data. Every
    row uses the Up filter, which keeps the gradients small."""
    raw = bytearray()
    above = None
    for y in range(height):
        row = b"".join(v.to_bytes(depth // 8, "big") for x in range(width) for v in pixel(x, y))
        above = above or bytes(len(row))
        raw.append(2)
        raw.extend((c - a) & 0xFF for c, a in zip(row, above))
        above = row

    header = struct.pack(">IIBBBBB", width, height, depth, color_type, 0, 0, 0)
    return (b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", header) + extra
            + chunk(b"IDAT", zlib.compress(bytes(raw), 9)) + chunk(b"IEND", b""))


def write_zip(name, entries, compression):
    with zipfile.ZipFile(OUT / name, "w") as archive:
        for entry, data in entries:
            info = zipfile.ZipInfo(entry, date_time=(2026, 1, 1, 0, 0, 0))
            info.compress_type = compression
            archive.writestr(info, data)


def write_tar(name, entries):
    """A tar archive whose names start with ./, as `tar -cf book.cbt .`
    writes them."""
    out = io.BytesIO()
    with tarfile.open(fileobj=out, mode="w", format=tarfile.USTAR_FORMAT) as archive:
        for entry, data in entries:
            info = tarfile.TarInfo("./" + entry)
            info.size = len(data)
            info.mtime = 1767225600
            archive.addfile(info, io.BytesIO(data))
        # The two zero blocks after the last file end the archive; tarfile
        # pads it on to 10 KiB.
        end = archive.offset + 2 * tarfile.BLOCKSIZE
    (OUT / name).write_bytes(out.getvalue()[:end])


def write_7z(name, entries):
    """A solid 7z archive without timestamps."""
    (OUT / name).unlink(missing_ok=True)
    with tempfile.TemporaryDirectory() as tmp:
        for entry, data in entries:
            path = pathlib.Path(tmp) / entry
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(data)
        command = ["7z", "a", "-t7z", "-ms=on", "-mx=9", "-mtm=off", "-mtc=off", "-mta=off", str(OUT / name)]
        subprocess.run(command + [entry for entry, _ in entries], cwd=tmp, check=True, stdout=subprocess.DEVNULL)


def solid(index):
    """A flat 30 x 40 page whose color names its reading-order index."""
    color = (index * 40 % 256, (255 - index * 40) % 256, 128)
    return png(30, 40, lambda x, y: color)


# Five pages in two folders, in natural order: ch1/p1, ch1/p2, ch1/p10,
# ch2/p1, ch2/p2. The junk entries and the text file are not pages.
NESTED = [
    ("ComicInfo.xml", b'<?xml version="1.0"?>\n<ComicInfo><Pages>'
     b'<Page Image="0" Bookmark="Opening"/><Page Image="3" Bookmark="Second act"/>'
     b'</Pages></ComicInfo>\n'),
    ("ch1/p10.png", solid(2)),
    ("ch1/p2.png", solid(1)),
    ("ch1/p1.png", solid(0)),
    ("ch2/p2.png", solid(4)),
    ("ch2/p1.png", solid(3)),
    ("__MACOSX/ch1/._p1.png", b"\x00\x05\x16\x07resource fork"),
    ("ch1/.hidden.png", solid(9)),
    ("notes.txt", b"not a page\n"),
]
write_zip("nested.cbz", NESTED, zipfile.ZIP_DEFLATED)
write_tar("nested.cbt", NESTED)
write_7z("nested.cb7", NESTED)


def strip(page, width, height):
    """Red names the page; green counts rows and blue counts columns, so a
    test can check that the strip joins pages without gaps."""
    return png(width, height, lambda x, y: (page * 60, y % 256, x % 256))


# A webtoon: two 120-pixel pages, one 300 wide that shrinks to a narrow
# viewport and one 60 wide that keeps its size. Stored, as many are.
write_zip(
    "webtoon.cbz",
    [
        ("001.png", strip(1, 120, 500)),
        ("002.png", strip(2, 120, 700)),
        ("003.png", strip(3, 300, 400)),
        ("004.png", strip(4, 60, 300)),
    ],
    zipfile.ZIP_STORED,
)


def quadrant(x, y):
    """Red, green / blue, white, in quadrants of 8 x 4 pixels: a test reads
    each quadrant's color to see where it went."""
    return [(255, 0, 0), (0, 255, 0), (0, 0, 255), (255, 255, 255)][(y >= 4) * 2 + (x >= 8)]


def quadrant_alpha(x, y):
    """The quadrants with the white one half transparent."""
    return quadrant(x, y) + ((128 if x >= 8 and y >= 4 else 255),)


def gray16(x, y):
    """The quadrants' luma in 16 bits."""
    red, green, blue = quadrant(x, y)
    return (round(0.299 * red + 0.587 * green + 0.114 * blue) * 257,)


# The Exif orientation 6, "rotate 90 degrees clockwise", as an eXIf chunk.
ROTATED = chunk(b"eXIf", b"MM\x00\x2a" + struct.pack(">IHHHIHHI", 8, 1, 0x0112, 3, 1, 6, 0, 0))


def encode(command, source, name, suffix=".png"):
    with tempfile.TemporaryDirectory() as tmp:
        path = pathlib.Path(tmp) / ("source" + suffix)
        path.write_bytes(source)
        subprocess.run(command + [str(path), str(OUT / "pictures" / name)], check=True, stdout=subprocess.DEVNULL)


# AVIF: 8-bit 4:2:0 in limited range; 10-bit 4:4:4 with premultiplied
# alpha, turned a quarter anticlockwise and then flipped top to bottom; and
# 12-bit gray.
encode(["avifenc", "-q", "90", "-y", "420", "-r", "limited", "-d", "8"], png(16, 8, quadrant), "quadrants.avif")
encode(["avifenc", "-q", "90", "-y", "444", "-d", "10", "--premultiply", "--irot", "1", "--imir", "0"],
       png(16, 8, quadrant_alpha, color_type=6), "quadrants-10bit.avif")
encode(["avifenc", "-q", "90", "-y", "400", "-d", "12"], png(16, 8, quadrant), "quadrants-gray12.avif")
# JPEG XL: lossless with alpha and orientation 6, in a container for the
# Exif box, and lossy 16-bit gray as a bare codestream.
encode(["cjxl", "-d", "0"], png(16, 8, quadrant_alpha, color_type=6, extra=ROTATED), "quadrants-rotated.jxl")
encode(["cjxl", "-d", "1", "--container=0"], png(16, 8, gray16, color_type=0, depth=16), "quadrants-gray16.jxl")
# A flat 5700 x 5700 picture, past the limit of 32 million pixels.
# Linear light: 55 of 255 is the middle gray 128 in sRGB.
encode(["cjxl", "-d", "1", "-x", "color_space=RGB_D65_SRG_Rel_Lin"], b"P6\n16 8\n255\n" + bytes([55] * 3 * 128), "linear.jxl", suffix=".ppm")
encode(["cjxl", "-d", "0", "-e", "1"], b"P5\n5700 5700\n255\n" + bytes(5700 * 5700), "huge.jxl", suffix=".pgm")
