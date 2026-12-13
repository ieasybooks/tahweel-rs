"""Install the pinned PDFium test runtime; builds and published crates never download it."""

import hashlib
import os
from pathlib import Path
import platform
import shutil
import sys
import tarfile
import tempfile
import urllib.request


ASSETS = {
    "linux-x64": (
        "d9a0530e58ba813240eb699ad47c1c699e4dd6f967941b4a76ca1e9e61f38d89",
        "lib/libpdfium.so",
    ),
    "linux-arm64": (
        "f45c3e58b3d1a478533ac19fd8a508e19c6bb847a98de6b320c0e51b14628971",
        "lib/libpdfium.so",
    ),
    "mac-arm64": (
        "ff8b91a67548f723170700a4b6ca68d4facf40c12996b503f33b7a8b440fbc45",
        "lib/libpdfium.dylib",
    ),
    "mac-x64": (
        "db2e919b147fb3135ee7a8c4ee6266facf0639c29c15f4b057b13d57a0101122",
        "lib/libpdfium.dylib",
    ),
    "win-x64": (
        "6b24b1d1247e2471ef90042546ec8500bffc3d6948b03c367bc148e87dd45489",
        "bin/pdfium.dll",
    ),
}


def main():
    system = {"linux": "linux", "darwin": "mac", "win32": "win"}[sys.platform]
    arch = {"x86_64": "x64", "amd64": "x64", "arm64": "arm64", "aarch64": "arm64"}[
        platform.machine().lower()
    ]
    target = f"{system}-{arch}"
    digest, relative_library = ASSETS[target]
    directory = Path(os.environ.get("RUNNER_TEMP", tempfile.gettempdir())) / "tahweel-pdfium-8206"
    directory.mkdir(parents=True, exist_ok=True)
    print(f"Installing PDFium chromium/8206 for {target}; disk: {shutil.disk_usage(directory)}")
    url = f"https://github.com/bblanchon/pdfium-binaries/releases/download/chromium/8206/pdfium-{target}.tgz"
    archive = directory / "pdfium.tgz"
    with urllib.request.urlopen(url, timeout=120) as response, archive.open("wb") as output:
        shutil.copyfileobj(response, output)
    if hashlib.sha256(archive.read_bytes()).hexdigest() != digest:
        raise ValueError("PDFium archive checksum does not match the pinned release")
    with tarfile.open(archive) as package:
        package.extractall(directory, filter="data")
    archive.unlink()
    library = directory / relative_library
    if not library.is_file():
        raise FileNotFoundError(library)
    with Path(os.environ["GITHUB_ENV"]).open("a", encoding="utf-8") as environment:
        environment.write(f"TAHWEEL_TEST_PDFIUM={library}\n")
    print(f"PDF tests will use {library}")


if __name__ == "__main__":
    main()
