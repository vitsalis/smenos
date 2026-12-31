from __future__ import annotations

from contextlib import contextmanager
import json
import os
from pathlib import Path
import shutil
import socket
import sys
import tempfile

WT_ROOT = Path(__file__).resolve().parent.parent

BUNDLE_MAP = {
    "AGENTS.md": "AGENTS.md",
    "CLAUDE.md": "CLAUDE.md",
    "prompt.md": "crates/agent/prompt.md",
    "skills/create-research-package/SKILL.md": ".agents/skills/create-research-package/SKILL.md",
    "docs/packages.md": "docs/packages.md",
    "docs/configuration.md": "docs/configuration.md",
}


def resolve_default_smenos_bin(repo_root: Path) -> Path:
    for candidate in (
        repo_root / "target" / "release" / "smenos",
        repo_root / "target" / "debug" / "smenos",
    ):
        if candidate.is_file() and os.access(candidate, os.X_OK):
            return candidate.resolve()
    raise FileNotFoundError(
        f"no compiled smenos binary under {repo_root}/target; run `cargo build --release --locked` first"
    )


def init_env(
    env_dir: Path,
    repo_root: Path = WT_ROOT,
    smenos_bin: Path | None = None,
    overwrite: bool = False,
) -> Path:
    env_dir = env_dir.resolve()
    if env_dir.exists() and any(env_dir.iterdir()) and not overwrite:
        raise FileExistsError(
            f"{env_dir} is non-empty; pass --overwrite or choose a fresh directory"
        )
    env_dir.mkdir(parents=True, exist_ok=True)
    binary = (
        smenos_bin.resolve()
        if smenos_bin is not None
        else resolve_default_smenos_bin(repo_root)
    )
    for bundle_rel, repo_rel in BUNDLE_MAP.items():
        src = repo_root / repo_rel
        dst = env_dir / bundle_rel
        dst.parent.mkdir(parents=True, exist_ok=True)
        if dst.is_symlink():
            dst.unlink()
        if src.is_symlink():
            if dst.exists():
                dst.unlink()
            os.symlink(os.readlink(src), dst)
        else:
            shutil.copyfile(src, dst)
    bin_dir = env_dir / "bin"
    bin_dir.mkdir(parents=True, exist_ok=True)
    target_bin = bin_dir / "smenos"
    if target_bin.exists() or target_bin.is_symlink():
        target_bin.unlink()
    os.symlink(binary, target_bin)
    return env_dir


def sync_back(env_dir: Path, repo_root: Path = WT_ROOT) -> list[str]:
    env_dir = env_dir.resolve()
    updated = []
    for bundle_rel, repo_rel in BUNDLE_MAP.items():
        src = env_dir / bundle_rel
        dst = repo_root / repo_rel
        if dst.is_symlink():
            link_target = os.readlink(dst)
            if src.is_symlink() and os.readlink(src) == link_target:
                continue
            target_in_env = (src.parent / link_target).resolve()
            if (
                src.is_file()
                and target_in_env.is_file()
                and src.read_bytes() != target_in_env.read_bytes()
            ):
                raise ValueError(
                    f"{bundle_rel} in {env_dir} diverges from symlink target {link_target}; "
                    f"edit {link_target} so the symlinked repo file stays in sync"
                )
            continue
        if not src.is_file():
            continue
        src_bytes = src.read_bytes()
        if not dst.is_file() or dst.read_bytes() != src_bytes:
            dst.parent.mkdir(parents=True, exist_ok=True)
            dst.write_bytes(src_bytes)
            updated.append(repo_rel)
    return updated


def validate_env(env_dir: Path) -> Path:
    env_dir = env_dir.resolve()
    missing = []
    for bundle_rel in BUNDLE_MAP:
        if not (env_dir / bundle_rel).is_file():
            missing.append(bundle_rel)
    bin_path = env_dir / "bin" / "smenos"
    if not bin_path.exists():
        missing.append("bin/smenos")
    if missing:
        raise FileNotFoundError(
            f"eval env {env_dir} is missing required entries: {', '.join(missing)}"
        )
    return env_dir


def read_unix_http_request(
    conn: socket.socket, timeout: float = 10.0
) -> tuple[str, bytes] | None:
    conn.settimeout(timeout)
    data = b""
    while b"\r\n\r\n" not in data:
        chunk = conn.recv(4096)
        if not chunk:
            return None
        data += chunk
    head, rest = data.split(b"\r\n\r\n", 1)
    lines = head.decode("utf-8", errors="replace").splitlines()
    if not lines:
        return None
    parts = lines[0].split(" ")
    path = parts[1] if len(parts) > 1 else ""
    clen = 0
    for line in lines[1:]:
        if line.lower().startswith("content-length:"):
            clen = int(line.split(":", 1)[1].strip())
    while len(rest) < clen:
        chunk = conn.recv(4096)
        if not chunk:
            break
        rest += chunk
    return path, rest


@contextmanager
def temp_dir_ignoring_errors(prefix: str, base_dir: str = "/var/tmp"):
    if sys.version_info >= (3, 10):
        with tempfile.TemporaryDirectory(
            dir=base_dir, prefix=prefix, ignore_cleanup_errors=True
        ) as tmp:
            yield Path(tmp)
    else:
        tmp = tempfile.mkdtemp(dir=base_dir, prefix=prefix)
        try:
            yield Path(tmp)
        finally:
            shutil.rmtree(tmp, ignore_errors=True)


def send_unix_chunked_json(conn: socket.socket, payload: dict) -> None:
    raw = json.dumps(payload).encode("utf-8")
    hex_len = f"{len(raw):x}".encode("ascii")
    conn.sendall(
        b"HTTP/1.1 200 OK\r\n"
        b"Content-Type: application/json\r\n"
        b"Transfer-Encoding: chunked\r\n\r\n"
        + hex_len
        + b"\r\n"
        + raw
        + b"\r\n0\r\n\r\n"
    )
