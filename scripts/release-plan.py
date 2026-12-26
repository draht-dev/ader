"""Read cargo metadata --locked --format-version 1 and write release job outputs."""

import json
import os
import sys

packages = json.load(sys.stdin)["packages"]
version, = (p["version"] for p in packages if p["name"] == "ader")
if "+" in version:
    sys.exit(f"version {version} has build metadata, which release file names do not allow")

tag = f"v{version}"
if os.environ["GITHUB_REF_TYPE"] == "tag" and os.environ["GITHUB_REF_NAME"] != tag:
    sys.exit(f"tag {os.environ['GITHUB_REF_NAME']} does not match crate version {version}")

# Freeze the choice once for the build matrix, manifest and release title. A manual
# rehearsal on a branch uses the same plan as a push of this version's tag.
linux_only = os.environ.get("ADER_LINUX_ONLY_TAG") == tag
targets = ["x86_64-unknown-linux-musl", "aarch64-unknown-linux-musl"]
if not linux_only:
    targets.append("aarch64-apple-darwin")

print(f"version={version}")
print(f"linux_only={str(linux_only).lower()}")
print(f"targets={json.dumps(targets)}")
