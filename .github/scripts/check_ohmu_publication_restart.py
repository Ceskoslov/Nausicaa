#!/usr/bin/env python3
"""Test Ohmu publication restart against the current Nausicaa checkout."""

import argparse
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tarfile
import tempfile


def run(ohmu: Path, revision: str) -> None:
    if sys.platform != "linux":
        raise SystemExit("The publication restart probe requires Linux.")
    root = Path(__file__).resolve().parents[2]
    commit = subprocess.check_output(
        ["git", "-C", ohmu, "rev-parse", "--verify", "--end-of-options", f"{revision}^{{commit}}"],
        text=True,
    ).strip()
    dependencies = {
        "agent-harness-core": root / "crates/harness-core",
        "agent-harness-provider-openai": root / "crates/provider-openai",
    }
    env = dict(os.environ)
    env.setdefault("CARGO_TARGET_DIR", str(root / "target/ohmu-publication-restart"))
    with tempfile.TemporaryDirectory(prefix="ohmu-publication-restart-") as directory:
        scratch = Path(directory)
        archive = scratch / "ohmu.tar"
        subprocess.run(
            ["git", "-C", ohmu, "archive", "--output", archive, commit, "Cargo.toml", "Cargo.lock", "crates"],
            check=True,
        )
        with tarfile.open(archive) as source:
            source.extractall(scratch, filter="data")

        with (scratch / "Cargo.toml").open("a", encoding="utf-8") as manifest:
            manifest.write('\n[patch."https://github.com/Ceskoslov/Nausicaa.git"]\n')
            for name, path in dependencies.items():
                manifest.write(f"{name} = {{ path = {json.dumps(str(path), ensure_ascii=False)} }}\n")
        shutil.copyfile(
            root / ".github/fixtures/ohmu_publication_restart.rs",
            scratch / "crates/ohmu-nausicaa/tests/publication_restart.rs",
        )

        subprocess.run(
            ["cargo", "update", "--offline", "-p", "agent-harness-core", "-p", "agent-harness-provider-openai"],
            cwd=scratch, env=env, check=True,
        )
        metadata = json.loads(subprocess.check_output(
            ["cargo", "metadata", "--locked", "--offline", "--format-version", "1"],
            cwd=scratch, env=env,
        ))
        for name, path in dependencies.items():
            packages = [package for package in metadata["packages"] if package["name"] == name]
            if (len(packages) != 1 or packages[0]["source"] is not None
                    or Path(packages[0]["manifest_path"]) != path / "Cargo.toml"):
                raise SystemExit(f"Expected exactly one local {name} at {path}")

        print(f"Checking Ohmu {commit} against the Nausicaa workspace at {root}", flush=True)
        subprocess.run(
            ["cargo", "test", "--locked", "--offline", "-p", "ohmu-nausicaa",
             "--test", "publication_restart", "--", "--nocapture"],
            cwd=scratch, env=env, check=True,
        )


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--ohmu", type=Path, required=True)
    parser.add_argument("--revision", default="HEAD")
    args = parser.parse_args()
    run(args.ohmu, args.revision)
