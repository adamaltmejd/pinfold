#!/usr/bin/env python3
"""Build one os-arch's builder/converter bootstrap without an installed builder."""

import hashlib
import itertools
import json
import lzma
import os
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
LIMIT = 512 * 1024 * 1024
# Host os-arch -> (Debian and Go architecture, Linux build machine).
# The guest root matches the host's architecture and is built natively.
TARGETS = {"linux-x64": ("amd64", "x86_64"), "darwin-arm64": ("arm64", "aarch64")}
# Files taken from these packages outside dpkg: the formatter's XFS tools and
# the libraries they link. Installing xfsprogs would also bring Python, ICU
# and device-mapper for tools pinfold never runs (xfs_scrub, xfs_io).
UNPACKED = {
    "xfsprogs": ["usr/sbin/mkfs.xfs", "usr/sbin/xfs_growfs"],
    "libinih1": ["usr/lib/{triplet}/libinih.so.1", "usr/lib/{triplet}/libinih.so.58"],
    "liburcu8t64": [
        "usr/lib/{triplet}/liburcu.so.8",
        "usr/lib/{triplet}/liburcu.so.8.1.0",
    ],
}


def run(*args, capture=False, cwd=None, env=None):
    return subprocess.run(
        [str(arg) for arg in args],
        check=True,
        stdout=subprocess.PIPE if capture else None,
        text=True,
        cwd=cwd,
        env=env,
    ).stdout


def digest(path):
    with path.open("rb") as source:
        return hashlib.file_digest(source, "sha256").hexdigest()


def fetch(url, target, expected):
    target.parent.mkdir(parents=True, exist_ok=True)
    # curl >= 8.4 also enforces max-filesize without Content-Length.
    run(
        "curl",
        "--disable",
        "--fail",
        "--silent",
        "--show-error",
        "--location",
        "--proto",
        "=https",
        "--proto-redir",
        "=https",
        "--connect-timeout",
        "15",
        "--max-time",
        "300",
        "--max-filesize",
        str(LIMIT),
        "--speed-limit",
        "1",
        "--speed-time",
        "30",
        "--output",
        target,
        url,
    )
    if target.stat().st_size > LIMIT or digest(target) != expected:
        raise ValueError(f"checksum/size mismatch: {url}")


def extract_source(archive, directory, prefix):
    if not hasattr(tarfile, "data_filter"):
        raise ValueError("Python tarfile.data_filter is required for source extraction")
    directory.mkdir()
    with tarfile.open(archive) as source:
        members = source.getmembers()
        if sum(member.size for member in members) > LIMIT:
            raise ValueError("expanded producer source exceeds 512 MiB")
        for member in members:
            parts = member.name.split("/")
            if parts[0] != prefix or ".." in parts:
                raise ValueError("producer source has an unexpected archive path")
        # The stdlib data filter also checks link targets and symlink ancestors,
        # rejects devices, strips special bits and ignores archived ownership.
        source.extractall(directory, members=members, filter="data")
    return directory / prefix


def discovery_helper(pins, go_asset, arch, work, root, expected_source):
    go_pin, bk = pins["go"], pins["buildkit"]
    if not re.fullmatch("[0-9a-f]{40}", bk["commit"]):
        raise ValueError("BuildKit source commit must be an exact lowercase object id")
    go_archive = work / f"go{go_pin['version']}.linux-{arch}.tar.gz"
    source_archive = work / f"buildkit-source-{bk['commit']}.tar.gz"
    fetch(go_asset["url"], go_archive, go_asset["sha256"])
    fetch(bk["source_url"], source_archive, bk["source_sha256"])
    go = extract_source(go_archive, work / "go-source", "go")
    source = extract_source(
        source_archive, work / "buildkit-source", f"buildkit-{bk['commit']}"
    )
    for name, expected in bk["source_files"].items():
        if digest(source / name) != expected:
            raise ValueError(f"BuildKit producer input checksum mismatch: {name}")
    package = source / "cmd/pinfold-discover"
    package.mkdir()
    helper_source = package / "main.go"
    shutil.copyfile(HERE / "discover/main.go", helper_source)
    if digest(helper_source) != expected_source:
        raise ValueError("discovery helper source changed during bootstrap preparation")
    environment = {
        "PATH": f"{go / 'bin'}:/usr/bin:/bin",
        "TMPDIR": str(work / "go-tmp"),
        "GOCACHE": str(work / "go-cache"),
        "GOMODCACHE": str(work / "go-modcache"),
        "GOPATH": str(work / "go-path"),
        "GOENV": "off",
        "GOWORK": "off",
        "GOTOOLCHAIN": "local",
        "GOPROXY": "off",
        "GOSUMDB": "off",
        "CGO_ENABLED": "0",
        "GOOS": "linux",
        "GOARCH": arch,
    }
    for name in ["TMPDIR", "GOCACHE", "GOMODCACHE", "GOPATH"]:
        Path(environment[name]).mkdir()
    compiler = run(go / "bin/go", "version", capture=True, env=environment).strip()
    if compiler != f"go version go{go_pin['version']} linux/{arch}":
        raise ValueError("downloaded Go compiler version differs from its pin")
    binary = root / "usr/local/bin/pinfold-discover"
    command = [
        str(go / "bin/go"),
        "build",
        "-mod=vendor",
        "-trimpath",
        "-buildvcs=false",
        "-ldflags",
        f"-s -w -X github.com/moby/buildkit/version.Version=v{bk['version']} "
        f"-X github.com/moby/buildkit/version.Revision={bk['commit']}",
        "-o",
        str(binary),
        "./cmd/pinfold-discover",
    ]
    run(*command, cwd=source, env=environment)
    binary.chmod(0o755)
    info = {
        "source_sha256": expected_source,
        "buildkit_commit": bk["commit"],
        "buildkit_source_sha256": bk["source_sha256"],
        "source_files": bk["source_files"],
        "compiler": compiler,
        "toolchain_sha256": go_asset["sha256"],
        "binary": {
            "path": "/usr/local/bin/pinfold-discover",
            "bytes": binary.stat().st_size,
            "sha256": digest(binary),
        },
        "command": command,
        "environment": environment,
        "build_info": run(
            go / "bin/go", "version", "-m", binary, capture=True, env=environment
        ),
    }
    return info, helper_source, [go_archive, source_archive]


def index_pins(index, names):
    """Version, architecture, SHA-256 and path of each named package in `index`."""
    pins, entry = {}, {}
    with lzma.open(index, "rt") as lines:
        for line in itertools.chain(lines, ["\n"]):
            if line == "\n":
                if entry.get("Package") in names:
                    pins[entry["Package"]] = [
                        entry[key]
                        for key in ["Version", "Architecture", "SHA256", "Filename"]
                    ]
                entry = {}
            elif not line[0].isspace():
                key, _, value = line.partition(":")
                entry[key] = value.strip()
    return pins


def unpack(rows, snapshot, index, triplet, work, root):
    if sorted(row[0] for row in rows) != sorted(UNPACKED):
        raise ValueError("unpacked package list differs from UNPACKED")
    # debootstrap checks its packages against the signed index; these bypass it.
    listed = index_pins(index, UNPACKED)
    for name, *pin in rows:
        if listed.get(name) != pin:
            raise ValueError(f"{name} pin differs from the signed package index")
        _, _, sha, path = pin
        deb = work / "unpacked" / path
        fetch(f"{snapshot}/{path}", deb, sha)
        contents = work / "unpacked" / name
        run("dpkg-deb", "--extract", deb, contents)
        paths = [entry.format(triplet=triplet) for entry in UNPACKED[name]]
        for relative in [*paths, f"usr/share/doc/{name}/copyright"]:
            source, target = contents / relative, root / relative
            if target.exists() or target.is_symlink():
                raise ValueError(f"{relative} is already in the root")
            target.parent.mkdir(parents=True, exist_ok=True)
            if source.is_symlink():
                link = os.readlink(source)
                # A link may only name a sibling this list also copies.
                if (
                    "/" in link
                    or (Path(relative).parent / link).as_posix() not in paths
                ):
                    raise ValueError(f"{relative} links outside the copied files")
                os.symlink(link, target)
            elif source.is_file():
                shutil.copy2(source, target)
            else:
                raise ValueError(f"{relative} is not a file in {name}")
    run("chroot", root, "/sbin/ldconfig")
    upstream = listed["xfsprogs"][0].split("-")[0]
    tools = {}
    for tool in ["mkfs.xfs", "xfs_growfs"]:
        # Runs the copied binary in the root, so a missing library fails here.
        tools[tool] = run("chroot", root, f"/usr/sbin/{tool}", "-V", capture=True)
        if f"version {upstream}" not in tools[tool]:
            raise ValueError(f"{tool} -V does not report xfsprogs {upstream}")
    return {
        "packages": {row[0]: row[1] for row in rows},
        "tools": {tool: text.strip() for tool, text in tools.items()},
    }


def build(os_arch, out, work):
    arch = TARGETS[os_arch][0]
    pins = json.loads((HERE / "pins.json").read_text())
    target_pins = pins["targets"][os_arch]
    package_list = f"packages-{os_arch}.tsv"
    unpacked_list = f"unpacked-{os_arch}.tsv"
    sources = {
        name: digest(HERE / name)
        for name in [
            "build.py",
            "pins.json",
            package_list,
            unpacked_list,
            "debian-archive.asc",
            "discover/main.go",
        ]
    }
    recipe = hashlib.sha256(
        json.dumps({"os_arch": os_arch, "sources": sources}, sort_keys=True).encode()
    ).hexdigest()
    if sources["debian-archive.asc"] != pins["keyring_sha256"]:
        raise ValueError("Debian signing key checksum mismatch")
    keyring = work / "debian.gpg"
    run("gpg", "--batch", "--dearmor", "--output", keyring, HERE / "debian-archive.asc")
    mirror = work / "mirror"
    suite = mirror / "dists/trixie"
    for name, key in [
        ("Release", "release_sha256"),
        ("Release.gpg", "release_signature_sha256"),
    ]:
        fetch(f"{pins['snapshot']}/dists/trixie/{name}", suite / name, pins[key])
    run("gpgv", "--keyring", keyring, suite / "Release.gpg", suite / "Release")
    index = f"main/binary-{arch}/Packages.xz"
    # Tie the pinned index to the authenticated Release as well as our pins.
    if not re.search(
        rf"^ {target_pins['packages_sha256']} +[0-9]+ {re.escape(index)}$",
        (suite / "Release").read_text(),
        re.MULTILINE,
    ):
        raise ValueError("package index absent from signed Release")
    fetch(
        f"{pins['snapshot']}/dists/trixie/{index}",
        suite / index,
        target_pins["packages_sha256"],
    )
    packages = [
        line.split("\t") for line in (HERE / package_list).read_text().splitlines()
    ]
    for *_, sha, path in packages:
        fetch(f"{pins['snapshot']}/{path}", mirror / path, sha)

    root = work / "root"
    # A file mirror makes debootstrap offline. Missing or extra dependencies fail
    # instead of resolving packages from another date or a live apt repository.
    run(
        "/usr/sbin/debootstrap",
        f"--arch={arch}",
        "--variant=minbase",
        "--include=ca-certificates,e2fsprogs,util-linux",
        "--force-check-sig",
        f"--keyring={keyring}",
        "trixie",
        root,
        f"file://{mirror}",
    )
    installed = run(
        "chroot",
        root,
        "dpkg-query",
        "-W",
        "-f=${Package}\t${Version}\t${Architecture}\n",
        capture=True,
    )
    expected = "".join("\t".join(row[:3]) + "\n" for row in packages)
    if "\n".join(sorted(installed.splitlines())) + "\n" != expected:
        raise ValueError(
            f"installed Debian package closure differs from {package_list}"
        )
    unpacked = unpack(
        [line.split("\t") for line in (HERE / unpacked_list).read_text().splitlines()],
        pins["snapshot"],
        suite / index,
        f"{TARGETS[os_arch][1]}-linux-gnu",
        work,
        root,
    )

    bk = target_pins["buildkit"]
    archive = work / "buildkit.tar.gz"
    fetch(bk["url"], archive, bk["sha256"])
    with tarfile.open(archive) as source:
        (root / "usr/local/bin").mkdir(parents=True, exist_ok=True)
        for name in ["buildctl", "buildkitd", "buildkit-runc"]:
            member = source.getmember(f"bin/{name}")
            if not member.isfile():
                raise ValueError(f"BuildKit {name} is not a regular file")
            target = root / "usr/local/bin" / name
            with source.extractfile(member) as reader, target.open("wb") as writer:
                shutil.copyfileobj(reader, writer)
            target.chmod(0o755)
    helper, helper_source, producer_archives = discovery_helper(
        pins, target_pins["go"], arch, work, root, sources["discover/main.go"]
    )
    for path in ["debootstrap", "var/lib/apt/lists", "var/cache/apt", "var/log"]:
        shutil.rmtree(root / path, ignore_errors=True)
        if path != "debootstrap":
            (root / path).mkdir(parents=True, exist_ok=True)
    for path in ["etc/resolv.conf", "etc/hostname", "etc/machine-id"]:
        (root / path).write_bytes(b"")
    (root / "etc/apt/sources.list").write_bytes(b"")
    for path in [
        "run",
        "tmp",
        "proc",
        "sys",
        "dev",
        "input",
        "work",
        "var/lib/buildkit",
    ]:
        (root / path).mkdir(parents=True, exist_ok=True)

    stage = work / "dist"
    stage.mkdir()
    disk = stage / "root.ext4"
    # This is the trial's tested bootstrap size, not a build/cache/output limit.
    with disk.open("wb") as target:
        target.truncate(512 * 1024 * 1024)
    run("/usr/sbin/mkfs.ext4", "-q", "-F", "-d", root, disk)
    root_info = {"bytes": disk.stat().st_size, "sha256": digest(disk)}
    asset = stage / "bootstrap.tar.gz"
    run(
        "tar",
        "--sort=name",
        "--mtime=@0",
        "--owner=0",
        "--group=0",
        "--numeric-owner",
        "-czf",
        asset,
        "-C",
        stage,
        "root.ext4",
    )
    if asset.stat().st_size > LIMIT:
        raise ValueError("compressed bootstrap exceeds the artifact download cap")
    artifact_sha = digest(asset)
    asset = asset.rename(stage / f"pinfold-builder-{os_arch}-{artifact_sha}.tar.gz")
    manifest = {
        "os_arch": os_arch,
        "recipe_sha256": recipe,
        "sources": sources,
        "pins": pins,
        "debian_packages": len(packages),
        "unpacked": unpacked,
        "root": root_info,
        "artifact": {
            "name": asset.name,
            "bytes": asset.stat().st_size,
            "sha256": artifact_sha,
        },
        "bit_identical_filesystem": False,
        "discovery_helper": helper,
        "tools": {
            "python": sys.version,
            "debootstrap": run("dpkg-query", "-W", "debootstrap", capture=True).strip(),
            "e2fsprogs": run("dpkg-query", "-W", "e2fsprogs", capture=True).strip(),
            "dpkg-deb": run("dpkg-query", "-W", "dpkg", capture=True).strip(),
            "curl": run("curl", "--version", capture=True).splitlines()[0],
            "gpgv": run("gpgv", "--version", capture=True).splitlines()[0],
            "tar": run("tar", "--version", capture=True).splitlines()[0],
        },
    }
    disk.unlink()
    (stage / "manifest.json").write_text(
        json.dumps(manifest, indent=2, sort_keys=True) + "\n"
    )
    for name in [package_list, unpacked_list, "pins.json", "debian-archive.asc"]:
        shutil.copyfile(HERE / name, stage / name)
    for name in ["Release", "Release.gpg"]:
        shutil.copyfile(suite / name, stage / name)
    shutil.copyfile(helper_source, stage / "discovery-main.go")
    (stage / "discovery-build.json").write_text(
        json.dumps(helper, indent=2, sort_keys=True) + "\n"
    )
    for archive in producer_archives:
        shutil.copyfile(archive, stage / archive.name)
    (stage / "SHA256SUMS").write_text(
        "".join(f"{digest(path)}  {path.name}\n" for path in sorted(stage.iterdir()))
    )
    stage.rename(out)
    print(json.dumps(manifest, sort_keys=True))


if __name__ == "__main__":
    os_arch = sys.argv[1] if len(sys.argv) == 3 else None
    if (
        os_arch not in TARGETS
        or os.geteuid() != 0
        or sys.platform != "linux"
        or os.uname().machine != TARGETS[os_arch][1]
    ):
        sys.exit(
            "usage: sudo python3 builder-root/build.py OS_ARCH NEW_OUTPUT_DIR\n"
            "linux-x64 builds on Linux x86_64, darwin-arm64 on Linux aarch64"
        )
    curl = tuple(map(int, run("curl", "--version", capture=True).split()[1].split(".")))
    if curl < (8, 4, 0):
        sys.exit("curl >= 8.4.0 is required for streaming download bounds")
    output = Path(sys.argv[2]).resolve()
    if output.exists():
        sys.exit("output directory already exists")
    output.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(
        prefix="builder-root-", dir=output.parent
    ) as temporary:
        build(os_arch, output, Path(temporary))
