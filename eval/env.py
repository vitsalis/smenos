import json
import os
from pathlib import Path
import shutil
import tempfile

WT_ROOT = Path(__file__).resolve().parent.parent

BUNDLE_MAP = {
    "AGENTS.md": "AGENTS.md",
    "CLAUDE.md": "CLAUDE.md",
    "prompt.md": "crates/agent/prompt.md",
    "skills/create-research-package/SKILL.md": ".agents/skills/create-research-package/SKILL.md",
    "docs/packages.md": "docs/packages.md",
    "docs/configuration.md": "docs/configuration.md",
    "docs/security.md": "docs/security.md",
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
        shutil.copyfile(src, dst)
    bin_dir = env_dir / "bin"
    bin_dir.mkdir(parents=True, exist_ok=True)
    target_bin = bin_dir / "smenos"
    if target_bin.exists() or target_bin.is_symlink():
        target_bin.unlink()
    os.symlink(binary, target_bin)
    meta = {
        "source_repo": str(repo_root),
        "smenos_bin": str(binary),
        "files": sorted(BUNDLE_MAP.keys()),
    }
    (env_dir / "env.json").write_text(
        json.dumps(meta, indent=2) + "\n", encoding="utf-8"
    )
    return env_dir


def sync_back(env_dir: Path, repo_root: Path = WT_ROOT) -> list[str]:
    env_dir = env_dir.resolve()
    updated = []
    for bundle_rel, repo_rel in BUNDLE_MAP.items():
        if bundle_rel == "CLAUDE.md" and (repo_root / "CLAUDE.md").is_symlink():
            continue
        src = env_dir / bundle_rel
        dst = repo_root / repo_rel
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


def make_ephemeral_env(
    repo_root: Path = WT_ROOT, smenos_bin: Path | None = None
) -> Path:
    scratch = Path(tempfile.mkdtemp(dir="/var/tmp", prefix="smenos-eval-env-"))
    return init_env(
        scratch, repo_root=repo_root, smenos_bin=smenos_bin, overwrite=True
    )
