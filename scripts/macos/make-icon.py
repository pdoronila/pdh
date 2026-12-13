# Writes PDH's 1024x1024 app icon PNG (stdlib only): scripts/macos/make-icon.sh turns it into PDH.icns.
import struct, sys, zlib
S = 1024
G = {
    "P": ["11110", "10001", "10001", "11110", "10000", "10000", "10000"],
    "D": ["11110", "10001", "10001", "10001", "10001", "10001", "11110"],
    "H": ["10001", "10001", "10001", "11111", "10001", "10001", "10001"],
}
MARGIN, RADIUS, CELL = 100, 180, 40
X0 = (S - 17 * CELL) // 2
Y0 = (S - 7 * CELL) // 2

def inside(x, y):
    lo, hi = MARGIN, S - 1 - MARGIN
    if x < lo or x > hi or y < lo or y > hi:
        return False
    cx = min(max(x, lo + RADIUS), hi - RADIUS)
    cy = min(max(y, lo + RADIUS), hi - RADIUS)
    return (x - cx) ** 2 + (y - cy) ** 2 <= RADIUS * RADIUS

def lit(x, y):
    if x < X0 or y < Y0:
        return False
    gx, gy = (x - X0) // CELL, (y - Y0) // CELL
    if gx >= 17 or gy >= 7:
        return False
    i, col = divmod(gx, 6)
    return col < 5 and G["PDH"[i]][gy][col] == "1"

rows = []
for y in range(S):
    t = y / (S - 1)
    bg = bytes((int(40 - 28 * t), int(52 - 36 * t), int(92 - 62 * t), 255))
    row = bytearray(b"\0")
    for x in range(S):
        row += (b"\xff\xff\xff\xff" if lit(x, y) else bg) if inside(x, y) else b"\0\0\0\0"
    rows.append(bytes(row))

def chunk(kind, data):
    return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data) & 0xFFFFFFFF)

png = (b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", S, S, 8, 6, 0, 0, 0))
       + chunk(b"IDAT", zlib.compress(b"".join(rows), 9)) + chunk(b"IEND", b""))
with open(sys.argv[1], "wb") as f:
    f.write(png)
