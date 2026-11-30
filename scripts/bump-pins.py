#!/usr/bin/env python3
"""Repin repository dependencies and tools (ARCHITECTURE.md, Pinned artifacts).

Policy:
- The host helper, infrastructure, image-tool, Rust and Cargo pins move only
  with a pinfold release.
- The Public Suffix List moves only with `--suffix-list`, which a manual
  release passes and the nightly does not. That run prints the allow entries
  newly refused or no longer refused; the release notes name them under
  "Caller changes".
- Versions only move up to stable releases and are never rehashed at the
  same version.
- The host helper takes the latest stable release once its assets exist.
  Other image tools wait seven full days after their last required asset was
  published; a missing publication time makes them ineligible.
- Cargo dependencies take the latest stable, non-yanked version.
- A publisher integrity failure aborts before any pin file is written.
"""

import argparse
import base64
import datetime
import hashlib
import json
import os
import re
import tomllib
import urllib.error
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
PROFILE = ROOT / "profile"
HOST_HELPER = ROOT / "crates" / "pinfold" / "host-helper.toml"
VMM = ROOT / "crates" / "pinfold" / "vmm.toml"
KERNEL = ROOT / "guest-kernel" / "pins"
SUFFIX_LIST = ROOT / "crates" / "pinfold" / "public_suffix_list.dat"
# Containerfile pins that move together, by ADD destination. An npm package
# comes after one whose dependencies or optionalDependencies name it at the
# same version.
IMAGE_TOOLS = {
    "bun": (PROFILE / "documents/Containerfile", ["/tmp/bun-aarch64.zip", "/tmp/bun-x64.zip"]),
    "fff": (
        PROFILE / "adam/Containerfile",
        [
            "/tmp/pi-fff.tgz",
            "/tmp/fff-bun.tgz",
            "/tmp/fff-bin-aarch64.tgz",
            "/tmp/fff-bin-x64.tgz",
        ],
    ),
    "ponytail": (PROFILE / "adam/Containerfile", ["/tmp/ponytail.tgz"]),
    "anydoc": (
        PROFILE / "documents/Containerfile",
        ["/tmp/anydoc.tgz", "/tmp/anydoc-aarch64.tgz", "/tmp/anydoc-x64.tgz"],
    ),
}
WAIT = datetime.timedelta(days=7)
VERSION = r"(?:0|[1-9]\d*)\.(?:0|[1-9]\d*)\.(?:0|[1-9]\d*)"


def fetch(url, github=False):
    headers = {
        "User-Agent": "pinfold-pin-updater (https://github.com/adamaltmejd/pinfold)"
    }
    if github:
        headers["Accept"] = "application/vnd.github+json"
        if os.environ.get("GH_TOKEN"):
            headers["Authorization"] = "Bearer " + os.environ["GH_TOKEN"]
    request = urllib.request.Request(url, headers=headers)
    with urllib.request.urlopen(request, timeout=60) as response:
        return response.read()


def version(text):
    if not isinstance(text, str) or not re.fullmatch(VERSION, text):
        return None
    return tuple(map(int, text.split(".")))


def old_enough(value, cutoff):
    """Whether timestamp `value` is at or before `cutoff`; None waits for nothing."""
    if cutoff is None:
        return True
    try:
        published = datetime.datetime.fromisoformat(value.replace("Z", "+00:00"))
    except (AttributeError, ValueError):
        return False
    return published.tzinfo is not None and published <= cutoff


def verified(url, algorithm, expected):
    """The sha256 of `url`'s bytes, which must hash to the publisher's digest."""
    data = fetch(url)
    if hashlib.new(algorithm, data).digest() != expected:
        raise ValueError(f"{url}: download does not match its publisher's digest")
    return hashlib.sha256(data).hexdigest()


# Each source takes one tool's pinned urls and returns None when they are
# current, else (current, target, rows): rows are the new (url, sha256) in the
# same order, or None while no version above current is eligible.


def github(urls, cutoff):
    parts = [
        re.fullmatch(
            rf"https://github\.com/([^/]+/[^/]+)/releases/download/(.*?)({VERSION})/([^/]+)",
            url,
        )
        for url in urls
    ]
    if not all(parts) or len({part.group(1, 2, 3) for part in parts}) != 1:
        raise ValueError(f"{urls[0]}: pins are not one GitHub release")
    repo, prefix, current = parts[0][1], parts[0][2], version(parts[0][3])
    # Asset names may include the version.
    names = [part[4] for part in parts]

    def asset_names(number):
        target = ".".join(map(str, number))
        return [name.replace(parts[0][3], target) for name in names]

    def number(release):
        tag = release.get("tag_name")
        if not isinstance(tag, str) or not tag.startswith(prefix):
            return None
        return version(tag.removeprefix(prefix))

    def complete(release):
        assets = {asset["name"]: asset for asset in release.get("assets", [])}
        return (
            not release.get("draft", True)
            and not release.get("prerelease", True)
            and old_enough(release.get("published_at"), cutoff)
            # Replacing an asset restarts its wait.
            and all(
                name in assets
                and old_enough(assets[name].get("created_at"), cutoff)
                and old_enough(assets[name].get("updated_at"), cutoff)
                for name in asset_names(number(release))
            )
        )

    api = f"https://api.github.com/repos/{repo}/releases"
    latest = json.loads(fetch(f"{api}/latest", github=True))
    ceiling = number(latest)
    if ceiling is None:
        raise ValueError(f"{repo}: latest release is not stable")
    if ceiling <= current:
        return None
    releases = [latest]
    # The host helper takes only the latest release. Waiting tools may take an older one.
    if cutoff is not None and not complete(latest):
        page = 1
        while True:
            batch = json.loads(fetch(f"{api}?per_page=100&page={page}", github=True))
            releases += batch
            if len(batch) < 100:
                break
            page += 1
    eligible = [
        (number(release), release)
        for release in releases
        if number(release) is not None
        and current < number(release) <= ceiling
        and complete(release)
    ]
    if not eligible:
        return current, ceiling, None
    target, release = max(eligible, key=lambda item: item[0])
    assets = {asset["name"]: asset for asset in release["assets"]}
    rows = []
    for name in asset_names(target):
        url, digest = assets[name]["browser_download_url"], assets[name].get("digest")
        if not url.startswith("https://github.com/"):
            raise ValueError(f"{url}: asset is outside github.com")
        if not re.fullmatch(r"sha256:[0-9a-f]{64}", digest or ""):
            raise ValueError(f"{url}: no publisher SHA-256")
        rows.append((url, verified(url, "sha256", bytes.fromhex(digest[7:]))))
    return current, target, rows


def npm(urls, cutoff):
    parts = [
        re.fullmatch(
            rf"https://registry\.npmjs\.org/((?:@[^/]+/)?[^/]+)/-/[^/]+-({VERSION})\.tgz",
            url,
        )
        for url in urls
    ]
    if not all(parts) or len({part[2] for part in parts}) != 1:
        raise ValueError(f"{urls[0]}: pins are not one npm version")
    names, current = [part[1] for part in parts], version(parts[0][2])
    packages = [
        json.loads(fetch(f"https://registry.npmjs.org/{name}")) for name in names
    ]
    ceiling = version(packages[0].get("dist-tags", {}).get("latest"))
    if ceiling is None:
        raise ValueError(f"{names[0]}: latest version is not stable")
    if ceiling <= current:
        return None

    def complete(candidate):
        manifests = [package["versions"].get(candidate) for package in packages]
        if not all(manifests):
            return False
        named = [
            manifest.get("dependencies", {}) | manifest.get("optionalDependencies", {})
            for manifest in manifests
        ]
        return all(
            any(earlier.get(name) == candidate for earlier in named[:index])
            for index, name in enumerate(names)
            if index
        ) and all(
            not manifest.get("deprecated")
            and old_enough(package.get("time", {}).get(candidate), cutoff)
            for package, manifest in zip(packages, manifests)
        )

    eligible = [
        (number, candidate)
        for candidate in packages[0]["versions"]
        if (number := version(candidate)) is not None
        and current < number <= ceiling
        and complete(candidate)
    ]
    if not eligible:
        return current, ceiling, None
    target, candidate = max(eligible)
    rows = []
    for package in packages:
        dist = package["versions"][candidate]["dist"]
        url = dist["tarball"]
        if not url.startswith("https://registry.npmjs.org/"):
            raise ValueError(f"{url}: tarball is outside registry.npmjs.org")
        # The strongest integrity hash; never npm's legacy SHA-1.
        checks = re.findall(
            r"(?:^|\s)sha(256|384|512)-(\S+)", dist.get("integrity", "")
        )
        if not checks:
            raise ValueError(f"{url}: no strong npm integrity")
        bits, digest = max(checks, key=lambda check: int(check[0]))
        rows.append(
            (url, verified(url, f"sha{bits}", base64.b64decode(digest, validate=True)))
        )
    return current, target, rows


SOURCES = [
    ("https://github.com/", github),
    ("https://registry.npmjs.org/", npm),
]


def replace(text, old, new):
    if text.count(old) != 1:
        raise ValueError(f"{old!r} is not exactly once in its pin file")
    return text.replace(old, new)


def repin_firecracker(texts, cutoff):
    """Move Firecracker in vmm.toml with the guest kernel release built for it
    and the guest config pins it implies. The release must already exist: the
    guest-kernel workflow publishes it, never this script."""
    vmm = tomllib.loads(texts[VMM])
    # Firecracker first, then the guest kernel for each os-arch: Linux's
    # vmlinux and macOS's arm64 Image, from the same release.
    firecracker, *kernels = vmm["asset"]
    current_firecracker, current_kernel = vmm["version"].split("+")
    pinned = re.search(r"^KERNEL=(\S+)$", texts[KERNEL], re.MULTILINE)[1]
    if pinned != current_kernel:
        raise ValueError(f"vmm.toml's kernel {current_kernel} is not KERNEL={pinned}")
    names = sorted(kernel["url"].rsplit("/", 1)[1] for kernel in kernels)
    if names != [f"Image-{pinned}", f"vmlinux-{pinned}"]:
        raise ValueError(f"vmm.toml's guest kernels are {names}")
    update = github([firecracker["url"]], cutoff)
    if update is None:
        return
    current, target, rows = update
    current, target = ".".join(map(str, current)), ".".join(map(str, target))
    if rows is None:
        print(f"firecracker {current}: {target} is not yet eligible")
        return
    tag = f"guest-kernel-{pinned}-firecracker-v{target}"
    try:
        release = json.loads(
            fetch(
                f"https://api.github.com/repos/adamaltmejd/pinfold/releases/tags/{tag}",
                github=True,
            )
        )
    except urllib.error.HTTPError as error:
        if error.code != 404:
            raise
        print(f"firecracker {current}: {target} awaits the guest kernel release {tag}")
        return
    assets = {asset["name"]: asset for asset in release.get("assets", [])}
    moves = []
    for kernel in kernels:
        name = kernel["url"].rsplit("/", 1)[1]
        if name not in assets:
            raise ValueError(f"{tag}: no {name}")
        kernel_url, digest = (
            assets[name]["browser_download_url"],
            assets[name].get("digest"),
        )
        if not re.fullmatch(r"sha256:[0-9a-f]{64}", digest or ""):
            raise ValueError(f"{kernel_url}: no publisher SHA-256")
        kernel_sha = verified(kernel_url, "sha256", bytes.fromhex(digest[7:]))
        moves += [(kernel["url"], kernel_url), (kernel["sha256"], kernel_sha)]
    [(url, sha)] = rows
    for arch in ["x86_64", "aarch64"]:
        config = fetch(
            "https://raw.githubusercontent.com/firecracker-microvm/firecracker/"
            f"v{target}/resources/guest_configs/"
            f"microvm-kernel-ci-{arch}-{pinned.rsplit('.', 1)[0]}.config"
        )
        key = f"{arch.upper()}_CONFIG_SHA256"
        old = re.search(rf"^{key}=[0-9a-f]{{64}}$", texts[KERNEL], re.MULTILINE)[0]
        texts[KERNEL] = replace(
            texts[KERNEL], old, f"{key}={hashlib.sha256(config).hexdigest()}"
        )
    print(f"firecracker {current} -> {target}, guest kernel -> {tag}")
    for old, new in [
        (firecracker["url"], url),
        (firecracker["sha256"], sha),
        *moves,
        (f'version = "{current_firecracker}+', f'version = "{target}+'),
    ]:
        texts[VMM] = replace(texts[VMM], old, new)


def repin_build_tools(texts):
    path = ROOT / "rust-toolchain.toml"
    current = tomllib.loads(texts[path])["toolchain"]["channel"]
    manifest = tomllib.loads(
        fetch("https://static.rust-lang.org/dist/channel-rust-stable.toml").decode()
    )
    target = manifest["pkg"]["rust"]["version"].split()[0]
    if version(current) is None or version(target) is None:
        raise ValueError("Rust toolchains must be stable versions")
    if version(target) > version(current):
        print(f"rust {current} -> {target}")
        texts[path] = replace(
            texts[path], f'channel = "{current}"', f'channel = "{target}"'
        )

    path = ROOT / "Cargo.toml"
    for name, dependency in tomllib.loads(texts[path])["workspace"][
        "dependencies"
    ].items():
        current = dependency if isinstance(dependency, str) else dependency["version"]
        metadata = json.loads(fetch(f"https://crates.io/api/v1/crates/{name}"))
        eligible = [
            (number, row["num"].split("+", 1)[0])
            for row in metadata["versions"]
            if (number := version(row["num"].split("+", 1)[0])) is not None
            and not row["yanked"]
        ]
        target = max(eligible)[1]
        # Requirements are deliberately raised across incompatible versions.
        if tuple(map(int, current.split("."))) >= version(target):
            continue
        pattern = (
            rf'(^\s*{re.escape(name)} = (?:\{{ version = )?"){re.escape(current)}(")'
        )
        texts[path], count = re.subn(
            pattern, lambda m: m[1] + target + m[2], texts[path], flags=re.MULTILINE
        )
        if count != 1:
            raise ValueError(f"{name}: cannot update Cargo requirement")
        print(f"{name} {current} -> {target}")


def repin_suffix_list(texts, move):
    path = SUFFIX_LIST
    target = fetch("https://publicsuffix.org/list/public_suffix_list.dat").decode()
    pattern = r"^// VERSION: (\d{4}-\d{2}-\d{2}_\d{2}-\d{2}-\d{2}_UTC)$"
    current = re.search(pattern, texts[path], re.MULTILINE)
    new = re.search(pattern, target, re.MULTILINE)
    if (
        not current
        or not new
        or not re.search(r"^// COMMIT: [0-9a-f]{40}$", target, re.MULTILINE)
    ):
        raise ValueError("Public Suffix List lacks its version or commit")
    if not all(
        marker in target
        for marker in (
            "// ===BEGIN ICANN DOMAINS===",
            "// ===END ICANN DOMAINS===",
            "// ===BEGIN PRIVATE DOMAINS===",
            "// ===END PRIVATE DOMAINS===",
            "\ncom\n",
        )
    ):
        raise ValueError("Public Suffix List is incomplete")
    if new[1] <= current[1]:
        return
    # A new list changes which allow entries the box spec refuses, a caller
    # change the nightly's notes cannot name, so only a manual release moves it.
    if not move:
        print(
            f"public suffix list {current[1]}: {new[1]} exists; --suffix-list moves it"
        )
        return
    print(f"public suffix list {current[1]} -> {new[1]}")
    old, now = refused_suffixes(texts[path]), refused_suffixes(target)
    for entry in sorted(now - old):
        print(f"  newly refused: .{entry}")
    for entry in sorted(old - now):
        print(f"  no longer refused: .{entry}")
    texts[path] = target


def refused_suffixes(text):
    """The names X whose `.X` allow entry core/plan.rs's
    on_or_above_public_suffix refuses: every rule, its marker stripped, and
    each name above it."""
    names = set()
    for line in text.split("\n"):
        line = line.strip()
        if not line or line.startswith("//"):
            continue
        if line.startswith("*."):
            line = line[2:]
        elif line.startswith("!"):
            line = line[1:]
        labels = line.lower().split(".")
        names.update(".".join(labels[i:]) for i in range(len(labels)))
    return names


def main():
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    parser.add_argument(
        "--suffix-list",
        action="store_true",
        help="also move the Public Suffix List (a caller change; manual releases only)",
    )
    args = parser.parse_args()
    recipes = sorted({path for path, _ in IMAGE_TOOLS.values()})
    texts = {
        path: path.read_text()
        for path in [
            *recipes,
            HOST_HELPER,
            VMM,
            KERNEL,
            ROOT / "rust-toolchain.toml",
            ROOT / "Cargo.toml",
            SUFFIX_LIST,
        ]
    }
    pins = {}
    for path in recipes:
        rows = re.findall(
            r"^ADD --checksum=sha256:([0-9a-f]{64}) (\S+) (\S+)$",
            texts[path],
            re.MULTILINE,
        )
        expected = [
            dest
            for source, dests in IMAGE_TOOLS.values()
            if source == path
            for dest in dests
        ]
        if sorted(dest for _, _, dest in rows) != sorted(expected):
            raise ValueError(f"{path}: ADD pins do not match IMAGE_TOOLS")
        pins.update({(path, dest): (url, sha) for sha, url, dest in rows})
    cutoff = datetime.datetime.now(datetime.timezone.utc) - WAIT
    tools = [
        (name, path, [pins[path, dest] for dest in dests], cutoff)
        for name, (path, dests) in IMAGE_TOOLS.items()
    ]
    for helper in tomllib.loads(texts[HOST_HELPER])["host_helper"]:
        rows = [(asset["url"], asset["sha256"]) for asset in helper["asset"]]
        tools.append((helper["name"], HOST_HELPER, rows, None))

    for name, path, rows, wait in tools:
        urls = [url for url, _ in rows]
        sources = [s for prefix, s in SOURCES if urls[0].startswith(prefix)]
        if not sources:
            raise ValueError(f"{urls[0]}: no upstream source")
        update = sources[0](urls, wait)
        if update is None:
            continue
        current, target, new_rows = update
        current, target = ".".join(map(str, current)), ".".join(map(str, target))
        if new_rows is None:
            # Also how a renamed or dropped asset shows; it never becomes eligible.
            print(f"{name} {current}: {target} is not yet eligible")
            continue
        print(f"{name} {current} -> {target}")
        for (old_url, old_sha), (url, sha) in zip(rows, new_rows, strict=True):
            texts[path] = replace(texts[path], old_url, url)
            texts[path] = replace(texts[path], old_sha, sha)
        if path == HOST_HELPER:
            texts[path] = replace(
                texts[path],
                f'name = "{name}"\nversion = "{current}"',
                f'name = "{name}"\nversion = "{target}"',
            )

    repin_firecracker(texts, cutoff)
    repin_build_tools(texts)
    repin_suffix_list(texts, args.suffix_list)
    for path, text in texts.items():
        if path != SUFFIX_LIST or args.suffix_list:
            path.write_text(text)


if __name__ == "__main__":
    main()
