"""Sign release metadata with the dedicated desktop update key, never an OS signing identity."""

import argparse
import base64
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess

from release_tool import (
    LINUX_APPIMAGES, LINUX_ARCHIVE, LINUX_ARM_ARCHIVE, MACOS_ARCHIVE,
    WINDOWS_ARCHIVE, WINDOWS_INSTALLER, dmg_name, sha256,
)

PUBLIC_KEY = Path(__file__).with_name("desktop-update-public.key")
ASSET = "suzaku-update.json"
# Ed25519 SubjectPublicKeyInfo prefix (RFC 8410). The desktop pins the 32 raw bytes.
ED25519_SPKI = bytes.fromhex("302a300506032b6570032100")


def manifest(files: Path, version: str) -> bytes:
    if not re.fullmatch(r"(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)", version):
        raise ValueError("Expected a stable numeric release version")
    candidates = [dmg_name(version, signed) for signed in (True, False)]
    images = [name for name in candidates if (files / name).is_file()]
    if len(images) != 1:
        raise ValueError("Expected exactly one macOS disk image")
    packages = {}
    for name in [WINDOWS_INSTALLER, WINDOWS_ARCHIVE, LINUX_ARCHIVE, LINUX_ARM_ARCHIVE, *LINUX_APPIMAGES, MACOS_ARCHIVE, *images]:
        path = files / name
        if path.is_symlink() or not path.is_file() or not 0 < path.stat().st_size <= 512 * 1024 * 1024:
            raise ValueError(f"Invalid desktop package {name}")
        packages[name] = {"size": path.stat().st_size, "sha256": sha256(path)}
    return json.dumps({"app": "jp.lipphardt.suzaku", "version": version, "packages": packages},
                      sort_keys=True, separators=(",", ":")).encode("ascii")


def sign(payload: bytes, private_key: bytes, expected_public_key: bytes, work: Path) -> bytes:
    # OpenSSL reads the private key from a pipe. Never write it to the workspace.
    public = subprocess.check_output(["openssl", "pkey", "-pubout", "-outform", "DER"], input=private_key)
    if public != ED25519_SPKI + expected_public_key:
        raise ValueError("Desktop signing key does not match the public key shipped in Suzaku")
    message = work / "manifest.json"
    message.write_bytes(payload)
    signature = subprocess.check_output(
        ["openssl", "pkeyutl", "-sign", "-rawin", "-inkey", "/dev/stdin", "-in", str(message)],
        input=private_key,
    )
    if len(signature) != 64:
        raise ValueError("Expected an Ed25519 signature")
    (work / "public.der").write_bytes(public)
    (work / "signature").write_bytes(signature)
    subprocess.run(
        ["openssl", "pkeyutl", "-verify", "-rawin", "-pubin", "-keyform", "DER",
         "-inkey", "public.der", "-in", "manifest.json", "-sigfile", "signature"],
        cwd=work, check=True, capture_output=True,
    )
    return json.dumps({
        "payload": base64.b64encode(payload).decode("ascii"),
        "signature": base64.b64encode(signature).decode("ascii"),
    }, separators=(",", ":")).encode("ascii") + b"\n"


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("files", type=Path)
    parser.add_argument("version")
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    key = os.environ.pop("DESKTOP_UPDATE_PRIVATE_KEY").encode("ascii")
    pin = base64.b64decode(PUBLIC_KEY.read_text().strip(), validate=True)
    args.output.mkdir(parents=True, exist_ok=False)
    signed = sign(manifest(args.files, args.version), key, pin, args.output)
    (args.output / ASSET).write_bytes(signed)
    print("Signed desktop update manifest", hashlib.sha256(signed).hexdigest())
