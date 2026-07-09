#!/usr/bin/env python3
"""Copy a pre-downloaded CTranslate2/faster-whisper model into LocalFlow."""

from __future__ import annotations

import os
import shutil
from pathlib import Path


ROOT = Path(__file__).resolve().parents[1]
DESTINATION = ROOT / "models" / "distil-small.en"
REQUIRED_FILES = {"config.json"}


def main() -> int:
    source_env = os.environ.get("LOCALFLOW_MODEL_SOURCE")
    if not source_env:
        print("Set LOCALFLOW_MODEL_SOURCE=/path/to/distil-small.en")
        return 2

    source = Path(source_env).expanduser().resolve()
    if not source.exists() or not source.is_dir():
        print(f"Model source is not a directory: {source}")
        return 2

    missing = [name for name in REQUIRED_FILES if not (source / name).exists()]
    if missing:
        print(f"Model source does not look complete. Missing: {', '.join(missing)}")
        return 2

    if DESTINATION.exists():
        for child in DESTINATION.iterdir():
            if child.name == ".gitkeep":
                continue
            if child.is_dir():
                shutil.rmtree(child)
            else:
                child.unlink()
    else:
        DESTINATION.mkdir(parents=True)

    for child in source.iterdir():
        target = DESTINATION / child.name
        if child.is_dir():
            shutil.copytree(child, target)
        else:
            shutil.copy2(child, target)

    print(f"Copied model to {DESTINATION}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
