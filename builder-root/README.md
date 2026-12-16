# Builder bootstrap

Image builds use the
[digest-pinned archive](https://github.com/adamaltmejd/pinfold/releases/download/builder-root-6881a3e5759ef9719cfff5be1c80d3aefa96485c431b364c36d1d2cb041e3fc7/pinfold-builder-darwin-arm64-6881a3e5759ef9719cfff5be1c80d3aefa96485c431b364c36d1d2cb041e3fc7.tar.gz)
from a published prerelease or the verified offline cache.

The `darwin-arm64` bootstrap builds an arm64 Linux guest root natively on
Linux aarch64.
Install debootstrap, dpkg, GnuPG, curl 8.4+, ca-certificates, e2fsprogs, GNU
tar and Python 3.11.4+ with `tarfile.data_filter`. Build into a new directory:

```sh
sudo python3 builder-root/build.py darwin-arm64 target/builder-root
cd target/builder-root
sha256sum -c SHA256SUMS
```

No installed BuildKit, Go or git is needed. `pins.json` fixes the Debian
snapshot, signed Release, package index, archive keys, BuildKit asset and
source commit/archive, committed Go module/vendor controls and Go compiler,
with the index, BuildKit asset and Go compiler for `darwin-arm64`.
`packages-darwin-arm64.tsv` fixes every package's name, version, architecture,
SHA-256 and snapshot path; `unpacked-darwin-arm64.tsv` does the same for the
packages whose files are copied in outside dpkg, and each of those rows must
match the signed package index. Downloads are HTTPS-only, at most 512 MiB and five
minutes each. Debootstrap runs against the downloaded file mirror with
signature verification required, then its installed closure is checked.

The artifact contains only a 512 MiB read-only `root.ext4`.
It includes Debian minbase,
CA certificates, e2fsprogs, util-linux and BuildKit's buildctl, buildkitd
and buildkit-runc, plus the compiled `pinfold-discover` native metadata helper.
From xfsprogs it takes only `mkfs.xfs` and `xfs_growfs`, with the libinih and
liburcu libraries they link and each package's copyright file, copied in
outside dpkg; the build runs both tools in the root.
Go and the upstream source/vendor tree remain producer inputs outside the root.
It includes no bootstrap init or transport service.

One finite builder VM queries host-frozen local configs on demand, then builds
with host-selected read-only OCI inputs. Conversion uses a fresh independent VM.

The manifest separates recipe identity (the os-arch and its source files),
raw root digest and compressed
artifact digest. Filesystem bytes are not claimed to be bit-identical
across builds. The archive filename contains its full SHA-256.
Host tool versions are recorded. Build inputs move together in reviewed
release work; never rehash an existing version. BuildKit uses the existing
stable-release/seven-day publisher-digest policy.

The producer downloads the pinned Go archive for the root's architecture
and the exact BuildKit
commit archive with the same HTTPS/digest bounds. Source extraction requires
their expected top-level directories, caps expanded file bytes at 512 MiB
per archive and uses the stdlib data filter. It compiles `discover/main.go`
in that module with its committed vendor tree: `-mod=vendor`, `-trimpath`,
`-buildvcs=false`, CGO disabled, local toolchain selection and module/sum
network access disabled. BuildKit version and commit are embedded explicitly.
No host compiler, caller Go settings or new module resolution is used.

The helper source joins the recipe identity. `manifest.json` and
`discovery-build.json` record its source/binary hashes, compiler, source pins,
build command, isolated environment and `go version -m` output. The output
also retains `discovery-main.go` and the exact Go/BuildKit producer archives.
`SHA256SUMS` covers these sidecars too; the bootstrap tar.gz still contains
only `root.ext4`. Go pins follow the same reviewed stable-release and
seven-full-day rule as the other producer tools.

The public archive keys are Debian's automatic keys for 12 and 13 and
stable key for 13, from `https://ftp-master.debian.org/keys.html`:

- `B8B80B5B623EAB6AD8775C45B7C5D7D6350947F8`
- `04B54C3CDCA79751B16BC6B5225629DF75B188BD`
- `41587F7DB8C774BCCF131416762F67A0B2C39DE4`

The workflow builds `darwin-arm64` on a native arm64 Linux runner and uploads build
artifacts only. Publishing is by hand: a prerelease tagged
`builder-root-<archive-sha256>` carrying every output file.

`crates/pinfold/builder.toml` embeds the intended URL and reviewed archive,
raw-root and recipe identities. A rebuild is not expected to reproduce
those bytes. The optional offline cache accepts the same exact archive,
independently of its sidecar manifest. With `archive` naming the tar.gz:

```sh
digest=6881a3e5759ef9719cfff5be1c80d3aefa96485c431b364c36d1d2cb041e3fc7
printf '%s  %s\n' "$digest" "$archive" | sha256sum -c -
cache="${XDG_CACHE_HOME:-$HOME/.cache}/pinfold/artifacts/builder/$digest"
mkdir -p "$cache"
install -m 600 "$archive" "$cache/pinfold-builder-darwin-arm64-$digest.tar.gz"
```

The CLI copies the offline archive into install staging when present;
otherwise it downloads the pinned URL over HTTPS into that staging area.
The archive copy or download is bounded to its pinned 115,863,410 bytes,
below the shared 512 MiB transfer cap, and checked against its embedded
size and SHA-256. The CLI streams only `root.ext4` into a fixed 0600 file,
checks its embedded raw size and SHA-256, and publishes the complete
`darwin-arm64/` install atomically. Acquisition, verification and installation
share one 300-second deadline and support cancellation. Every use verifies
the raw root again. Damaged installed bytes are refused with
`builder-integrity`; remove the `darwin-arm64/` install to reinstall. Embedded
digests remain authority if bytes at the public URL change. Completed
images launch without this bootstrap.
