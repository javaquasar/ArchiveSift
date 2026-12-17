"""Stage or verify the public Windows distribution."""

import argparse
import hashlib
import shutil
from pathlib import Path


BINARIES = ("archive-sift.exe", "archive-sift-mcp.exe", "archive-sift-firefox.exe")
PUBLIC_FILES = (
    "browser/firefox/background.js",
    "browser/firefox/manifest.json",
    "docs/AGENT_CONTROL.md",
    "docs/FIREFOX_BRIDGE.md",
    "docs/releases/0.3.0/NOTES.md",
    "scripts/install_firefox_bridge.py",
)
MANIFEST = "SHA256SUMS"


def hashes(directory):
    lines = []
    for name in sorted((*BINARIES, *PUBLIC_FILES)):
        file = directory / name
        if not file.is_file() or file.stat().st_size == 0:
            raise SystemExit(f"Missing or empty artifact file: {name}")
        with file.open("rb") as stream:
            digest = hashlib.file_digest(stream, "sha256").hexdigest()
        lines.append(f"{digest}  {name}\n")
    return "".join(lines)


def stage(directory, bin_dir):
    root = Path(__file__).resolve().parent.parent
    sources = [(bin_dir / name, name) for name in BINARIES]
    sources.extend((root / name, name) for name in PUBLIC_FILES)
    for source, name in sources:
        if not source.is_file() or source.stat().st_size == 0:
            raise SystemExit(f"Missing or empty build input: {name}")
    directory.mkdir(parents=True)
    for source, name in sources:
        destination = directory / name
        destination.parent.mkdir(exist_ok=True, parents=True)
        shutil.copyfile(source, destination)
    (directory / MANIFEST).write_text(hashes(directory), encoding="utf-8", newline="\n")


def verify(directory):
    actual = {file.relative_to(directory).as_posix() for file in directory.rglob("*")
              if file.is_file()}
    expected = set((*BINARIES, *PUBLIC_FILES, MANIFEST))
    if actual != expected:
        raise SystemExit(f"Unexpected artifact layout. Missing: {sorted(expected - actual)}. "
                         f"Extra: {sorted(actual - expected)}.")
    if (directory / MANIFEST).read_text(encoding="utf-8") != hashes(directory):
        raise SystemExit("Artifact checksums do not match.")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    operation = parser.add_mutually_exclusive_group(required=True)
    operation.add_argument("--stage", type=Path)
    operation.add_argument("--verify", type=Path)
    parser.add_argument("--bin-dir", default=Path("target/release"), type=Path)
    args = parser.parse_args()
    if args.stage:
        stage(args.stage, args.bin_dir)
        verify(args.stage)
    else:
        verify(args.verify)


if __name__ == "__main__":
    main()
