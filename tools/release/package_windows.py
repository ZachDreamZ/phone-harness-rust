"""Package a Windows release executable as an MCP bundle. Requires Python 3.11+."""

import argparse
import hashlib
import json
from pathlib import Path
import tomllib
import zipfile


def package(binary: Path, output: Path) -> None:
    root = Path(__file__).resolve().parents[2]
    project = tomllib.loads((root / "Cargo.toml").read_text(encoding="utf-8"))["package"]
    executable = binary.read_bytes()
    if not executable.startswith(b"MZ"):
        raise ValueError("Expected a Windows executable")

    entry = "server/phone_harness_rust.exe"
    manifest = {
        "manifest_version": "0.3",
        "name": "phone-harness-rust",
        "display_name": "Phone Harness",
        "version": project["version"],
        "description": project["description"],
        "author": {"name": "ZachDreamZ", "url": "https://github.com/ZachDreamZ"},
        "repository": {"type": "git", "url": project["repository"] + ".git"},
        "license": project["license"],
        "keywords": project["keywords"],
        "compatibility": {"platforms": ["win32"]},
        "server": {
            "type": "binary",
            "entry_point": entry,
            "mcp_config": {"command": "${__dirname}/" + entry, "args": [], "env": {}},
        },
    }
    output.mkdir(parents=True, exist_ok=True)
    exe = output / "phone_harness_rust-windows-x86_64.exe"
    exe.write_bytes(executable)
    bundle = output / "phone-harness-rust.mcpb"
    with zipfile.ZipFile(bundle, "w") as archive:
        # Fixed ZIP timestamps keep the hash independent of packaging time.
        archive.writestr(zipfile.ZipInfo("manifest.json"), json.dumps(manifest, indent=2) + "\n")
        archive.writestr(zipfile.ZipInfo(entry), executable, zipfile.ZIP_DEFLATED, 9)

    with (output / "SHA256SUMS.txt").open("w", encoding="ascii", newline="\n") as sums:
        for asset in (bundle, exe):
            digest = hashlib.sha256(asset.read_bytes()).hexdigest()
            sums.write(f"{digest}  {asset.name}\n")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    package(args.binary, args.output)
