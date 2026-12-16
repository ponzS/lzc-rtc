"""Measure a linked consumer of the public API without test-only dependencies."""
import argparse
import gzip
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parent.parent


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--data-channel", action="store_true")
    channels = parser.parse_args().data_channel
    features = '["data-channel"]' if channels else '[]'
    manifest = (ROOT / "Cargo.toml").read_text(encoding="utf-8")
    profiles = manifest[manifest.index("[profile.release]"):manifest.index("[dev-dependencies]")]
    target = ROOT / "target"
    target.mkdir(exist_ok=True)
    # The consumer gets its own manifest. Cargo examples can enable dev features
    # in the DTLS provider even if the receiver is never called.
    with tempfile.TemporaryDirectory(dir=target) as work:
        where = Path(work)
        shutil.copy(ROOT / "Cargo.lock", where)
        shutil.copy(ROOT / "spec-tests/size.rs", where / "main.rs")
        (where / "Cargo.toml").write_text(
            f"""[package]
name = "rtc-size-probe"
version = "0.0.0"
edition = "2024"

[dependencies]
lzc-rtc = {{ path = "../..", features = {features} }}

[[bin]]
name = "rtc-size-probe"
path = "main.rs"

{profiles}
""", encoding="utf-8")
        env = dict(os.environ, CARGO_TARGET_DIR=str(target))
        # Retain production versions from the project lock and prune test crates.
        tree = subprocess.check_output(
            ["cargo", "tree", "--offline", "--edges", "normal", "--prefix", "none"],
            cwd=where, env=env, text=True)
        if any(line.startswith("str0m ") for line in tree.splitlines()):
            raise RuntimeError("the full WebRTC stack entered the production build")
        if any(line.startswith("sctp-proto ") for line in tree.splitlines()) != channels:
            raise RuntimeError("SCTP dependency does not match selected features")
        subprocess.run(["cargo", "build", "--profile", "compact", "--offline", "--locked"],
                       cwd=where, env=env, check=True)
        exe = target / "compact" / ("rtc-size-probe.exe" if os.name == "nt" else "rtc-size-probe")
        data = exe.read_bytes()
        packed = (subprocess.check_output(["gzip", "-6nc", str(exe)])
                  if shutil.which("gzip") else gzip.compress(data, compresslevel=6, mtime=0))
        print(json.dumps(dict(binary_bytes=len(data), gzip6_bytes=len(packed))))


if __name__ == "__main__":
    main()
