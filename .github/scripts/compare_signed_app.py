import hashlib
import json
import subprocess
import sys
import tempfile
from pathlib import Path

MACHO_MAGICS = (b"\xcf\xfa\xed\xfe", b"\xca\xfe\xba\xbe")
THIN_MAGIC = b"\xcf\xfa\xed\xfe"
LC_SEGMENT_64 = 0x19
SIGNATURE_DIRECTORY = "_CodeSignature"
STAPLED_TICKET = "Contents/CodeResources"


def is_macho(data):
    return data[:4] in MACHO_MAGICS


def slice_offsets(data):
    if data[:4] == THIN_MAGIC:
        return [0]
    count = int.from_bytes(data[4:8], "big")
    return [int.from_bytes(data[8 + 20 * index + 8:8 + 20 * index + 12], "big") for index in range(count)]


def linkedit_vmsize_positions(data):
    positions = []
    for base in slice_offsets(data):
        if data[base:base + 4] != THIN_MAGIC:
            continue
        commands = int.from_bytes(data[base + 16:base + 20], "little")
        cursor = base + 32
        for _ in range(commands):
            command = int.from_bytes(data[cursor:cursor + 4], "little")
            size = int.from_bytes(data[cursor + 4:cursor + 8], "little")
            if command == LC_SEGMENT_64 and data[cursor + 8:cursor + 24].rstrip(b"\0") == b"__LINKEDIT":
                positions.append(cursor + 32)
            cursor += size
    return positions


def unsigned_digest(data, folder):
    path = Path(tempfile.mkstemp(dir=folder)[1])
    path.write_bytes(data)
    subprocess.run(["/usr/bin/codesign", "--remove-signature", str(path)], capture_output=True, check=False)
    stripped = bytearray(path.read_bytes())
    path.unlink()
    for position in linkedit_vmsize_positions(stripped):
        stripped[position:position + 8] = bytes(8)
    return hashlib.sha256(bytes(stripped)).hexdigest()


def entries(root):
    rows = {}
    for path in sorted(root.rglob("*")):
        relative = path.relative_to(root).as_posix()
        if SIGNATURE_DIRECTORY in relative.split("/"):
            continue
        if path.is_symlink():
            rows[relative] = ("link", str(path.readlink()))
        elif path.is_file():
            rows[relative] = ("file", path)
    return rows


def compare(unsigned_root, signed_root):
    before, after = entries(unsigned_root), entries(signed_root)
    problems = []
    signature_only = []
    with tempfile.TemporaryDirectory() as folder:
        for relative in sorted(set(before) | set(after)):
            if relative not in after:
                problems.append(f"removed {relative}")
                continue
            if relative not in before:
                if relative != STAPLED_TICKET:
                    problems.append(f"added {relative}")
                continue
            kind, left = before[relative]
            kind_after, right = after[relative]
            if kind != kind_after or kind == "link":
                if (kind, left) != (kind_after, right):
                    problems.append(f"link or type changed {relative}")
                continue
            data, data_after = left.read_bytes(), right.read_bytes()
            if data == data_after:
                continue
            if is_macho(data) and is_macho(data_after) and unsigned_digest(data, folder) == unsigned_digest(data_after, folder):
                signature_only.append(relative)
                continue
            problems.append(f"content changed {relative}")
    return {"signature_only": signature_only, "problems": problems, "status": "FAIL" if problems or not signature_only else "PASS"}


def main():
    result = compare(Path(sys.argv[1]), Path(sys.argv[2]))
    print(json.dumps(result, indent=1))
    return 0 if result["status"] == "PASS" else 1


if __name__ == "__main__":
    sys.exit(main())
