"""Install the pinned OpenAI Codex CLI into the Android arm64 Alpine image."""
import argparse
import hashlib
from pathlib import Path
import shutil
import subprocess
import tarfile
import tempfile

VERSION = "0.179.0"
NAME = "codex-aarch64-unknown-linux-musl"
RELEASE = f"https://github.com/openai/codex/releases/download/rust-v{VERSION}"
ARCHIVE_SHA256 = "822d7addc8c196cb61a6e34a6f5f95bbd8a60932c348784e70d6535582097a04"


def sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as source:
        for block in iter(lambda: source.read(1024 * 1024), b""):
            digest.update(block)
    return digest.hexdigest()


def prepare(rootfs: Path) -> None:
    target = rootfs / "usr/local/bin/codex"
    target.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=rootfs.parent) as directory:
        archive = Path(directory) / "codex.tar.gz"
        subprocess.run([
            "curl", "-fsSL", "--proto", "=https", "--retry", "3",
            "--connect-timeout", "30", "--max-time", "900",
            "-o", str(archive), f"{RELEASE}/{NAME}.tar.gz",
        ], check=True)
        if sha256(archive) != ARCHIVE_SHA256:
            raise ValueError(f"{NAME}.tar.gz SHA-256 mismatch")
        binary = Path(directory) / "codex"
        with tarfile.open(archive, "r:gz") as tar:
            member = tar.getmember(NAME)
            if not member.isfile() or not member.size:
                raise ValueError(f"Expected nonempty regular file: {NAME}")
            with tar.extractfile(member) as source, binary.open("wb") as output:
                shutil.copyfileobj(source, output)
        if sha256(binary) != "ee3d5dc0b4aa3dd3ad758d580b91dac0e88a464d24e49c4e506d965969bbf6ac":
            raise ValueError("Codex executable SHA-256 mismatch")
        binary.chmod(0o755)
        binary.replace(target)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("rootfs", type=Path)
    args = parser.parse_args()
    prepare(args.rootfs)
