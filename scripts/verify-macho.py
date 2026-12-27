"""Check the thin arm64 executable and the page hashes emitted by the cross-linker."""

import hashlib
import struct
import sys
from pathlib import Path


def fail(message):
    sys.exit(f"verify-binary: {message}")


def check_pages(image, start, size):
    # The signature SuperBlob and its primary CodeDirectory are big-endian.
    blob = image[start:start + size]
    magic, length, count = struct.unpack_from(">3I", blob)
    if magic != 0xFADE0CC0 or not 12 + count * 8 <= length <= size:
        fail("invalid embedded signature")
    entries = struct.iter_unpack(">II", blob[12:12 + count * 8])
    primary = [offset for slot, offset in entries if slot == 0]
    if len(primary) != 1 or primary[0] < 12 + count * 8:
        fail("expected one primary CodeDirectory")
    cd = blob[primary[0]:length]
    magic, length, _, _, hashes, _, _, slots, limit, width, kind, _, shift = struct.unpack_from(">9I4B", cd)
    if magic != 0xFADE0C02 or hashes < 44 or not hashes + slots * width <= length <= len(cd):
        fail("invalid CodeDirectory or hash table")
    if kind != 2 or width != hashlib.sha256().digest_size or not 0 < shift < 32:
        fail("expected a paged SHA-256 CodeDirectory")
    page = 1 << shift
    if limit != start or slots != (limit + page - 1) // page:
        fail("signature does not cover all bytes before LC_CODE_SIGNATURE")
    for index in range(slots):
        pos = index * page
        expected = hashes + index * width
        digest = hashlib.sha256(image[pos:min(pos + page, limit)]).digest()
        if digest != cd[expected:expected + width]:
            fail(f"code signature hash mismatch on page {index} at offset {pos}")
    print(f"code signature: all {slots} SHA-256 page hashes match")


def verify(image, host):
    # Mach-O load commands use the executable's byte order (little-endian on arm64).
    magic, cpu, _, kind, count, size, _, _ = struct.unpack_from("<8I", image)
    if (magic, cpu, kind) != (0xFEEDFACF, 0x0100000C, 2):
        fail("expected a thin arm64 Mach-O executable")
    offset = 32
    end = offset + size
    minimum = signature = None
    for _ in range(count):
        cmd, length = struct.unpack_from("<II", image, offset)
        if length < 8 or offset + length > end or end > len(image):
            fail("invalid Mach-O load command")
        if cmd == 0x32:  # LC_BUILD_VERSION
            platform, minimum_os = struct.unpack_from("<II", image, offset + 8)
            if length < 24 or platform != 1 or minimum is not None or not minimum_os:
                fail("invalid macOS build version")
            minimum = minimum_os >> 16, (minimum_os >> 8) & 255, minimum_os & 255
        elif cmd == 0x1D:  # LC_CODE_SIGNATURE
            if length != 16 or signature is not None:
                fail("invalid code signature command")
            signature = struct.unpack_from("<II", image, offset + 8)
        offset += length
    if offset != end or minimum is None:
        fail("missing or invalid LC_BUILD_VERSION")
    target = Path(__file__).with_name("macos-target").read_text().strip()
    major, minor = map(int, target.split("."))
    version = ".".join(map(str, minimum))
    if minimum > (major, minor, 0):
        fail(f"requires macOS {version}, above the deployment target {target}")
    print(f"minimum macOS: {version}")
    if not signature or signature[0] < end or not signature[1] or sum(signature) > len(image):
        fail("missing or invalid embedded code signature")
    if host != "Darwin":
        check_pages(image, *signature)


try:
    verify(Path(sys.argv[1]).read_bytes(), sys.argv[2])
except struct.error:
    fail("truncated Mach-O header or signature")
