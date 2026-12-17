#!/usr/bin/env python3
"""Check the mobile artifact's resolved Lightning dependency before reading its monitors.

The mobile release commits Cargo.lock alongside its generated bindings. Compare registry
source, version, and checksum, rather than assuming that both dependencies use git revisions.
Only Python's standard library is needed on macOS and Android CI runners.
"""
import argparse
import os
import pathlib
import re
import sys
import urllib.error
import urllib.request


def lightning_identity(lock, required_version=None):
    matches = []
    for block in lock.split("[[package]]")[1:]:
        fields = dict(re.findall(r'^([a-z_]+) = "([^"\n]*)"$', block, re.MULTILINE))
        if fields.get("name") != "lightning":
            continue
        if required_version is None or fields.get("version") == required_version:
            identity = tuple(fields.get(key) for key in ("version", "source", "checksum"))
            if not all(identity) or not identity[1].startswith("registry+"):
                raise ValueError("expected a checksummed registry Lightning dependency")
            matches.append(identity)
    if len(matches) != 1:
        raise ValueError("expected exactly one matching Lightning package in Cargo.lock")
    return matches[0]


def node_lightning_identity(lock):
    # The release lockfile also contains older LDK versions for upstream migration tests.
    # Follow the built root package's dependency, not every package named lightning.
    roots = []
    for block in lock.split("[[package]]")[1:]:
        fields = dict(re.findall(r'^([a-z_]+) = "([^"\n]*)"$', block, re.MULTILINE))
        if fields.get("name") == "ldk-node" and "source" not in fields:
            roots.append(block)
    if len(roots) != 1:
        raise ValueError("expected exactly one root LDK Node package in release Cargo.lock")
    dependencies = re.findall(r'^ "lightning(?: ([^"\s]+))?",$', roots[0], re.MULTILINE)
    if len(dependencies) != 1:
        raise ValueError("cannot identify LDK Node's resolved Lightning dependency")
    return lightning_identity(lock, dependencies[0] or None)


def artifact(root, platform):
    if platform == "ios":
        project = (root / "ios/StableChannels/project.yml").read_text()
        match = re.search(r'ldk-node:\s+url:\s+(https://github\.com/[^\s]+)\s+exactVersion:\s+"([^"\s]+)"', project)
        if not match:
            raise ValueError("cannot locate the pinned iOS LDK Node package")
        repository, version = match.groups()
        repository = repository.removesuffix(".git")
    else:
        gradle = (root / "android/app/build.gradle.kts").read_text()
        versions = re.findall(r'implementation\("org\.lightningdevkit:ldk-node-android:([^"\s]+)@aar"\)', gradle)
        settings = (root / "android/settings.gradle.kts").read_text()
        repositories = re.findall(r'url = uri\("(https://github\.com/[^"\s]+?)/releases/download"\)', settings)
        if len(versions) != 1 or len(repositories) != 1:
            raise ValueError("cannot locate the pinned Android LDK Node artifact")
        repository, version = repositories[0], versions[0]
    if not re.fullmatch(r'[0-9A-Za-z.+-]+', version):
        raise ValueError("invalid LDK Node release version")
    return repository, version


def check(root, platform, node_lock=None):
    repository, version = artifact(root, platform)
    manifest = (root / "mobile/force-close/Cargo.toml").read_text()
    match = re.search(r'^lightning = \{ version = "=([^"\s]+)"', manifest, re.MULTILINE)
    if not match:
        raise ValueError("force-close must pin an exact registry Lightning version")
    ours = lightning_identity((root / "Cargo.lock").read_text(), match.group(1))
    if node_lock is None:
        path = repository.removeprefix("https://github.com/")
        url = "https://raw.githubusercontent.com/{}/v{}/Cargo.lock".format(path, version)
        try:
            with urllib.request.urlopen(url, timeout=30) as response:
                lock = response.read().decode("utf-8")
        except (urllib.error.URLError, TimeoutError) as error:
            raise ValueError(
                f"cannot read {url}: {error}. For an offline build, set LDK_NODE_RELEASE_LOCKFILE "
                f"to the Cargo.lock from {repository} tag v{version}"
            ) from error
    else:
        lock = pathlib.Path(node_lock).read_text()
    theirs = node_lightning_identity(lock)
    if ours != theirs:
        raise ValueError("LDK Node {} resolves Lightning {}, but force-close resolves {}".format(version, theirs, ours))
    print("{} LDK Node {} and force-close use Lightning {} ({})".format(platform, version, ours[0], ours[1]))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("platform", choices=("ios", "android"))
    parser.add_argument("--node-lock", default=os.environ.get("LDK_NODE_RELEASE_LOCKFILE"),
                        help="local release lockfile, for validating an artifact before publication")
    args = parser.parse_args()
    try:
        check(pathlib.Path(__file__).resolve().parents[2], args.platform, args.node_lock)
    except Exception as error:
        sys.exit("error: {}".format(error))
