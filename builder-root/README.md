# Builder bootstrap

Image builds use the
[digest-pinned archive](https://github.com/adamaltmejd/pinfold/releases/download/builder-root-e39424f4e0d84c7b6b48ae646e839a2777caa17737eaf28f820cad9133b0bdac/pinfold-builder-darwin-arm64-e39424f4e0d84c7b6b48ae646e839a2777caa17737eaf28f820cad9133b0bdac.tar.gz)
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

No installed BuildKit is needed. `pins.json` fixes the Debian snapshot, signed
Release, package index, archive keys and BuildKit asset.
`packages-darwin-arm64.tsv` fixes every package's name, version, architecture,
SHA-256 and snapshot path; `unpacked-darwin-arm64.tsv` does the same for the
packages whose files are copied in outside dpkg, and each of those rows must
match the signed package index. Downloads are HTTPS-only, at most 512 MiB and five
minutes each. Debootstrap runs against the downloaded file mirror with
signature verification required, then its installed closure is checked.

The artifact contains only a 512 MiB read-only `root.ext4`.
It includes Debian minbase,
CA certificates, e2fsprogs, util-linux and BuildKit's buildctl, buildkitd
and buildkit-runc.
From xfsprogs it takes only `mkfs.xfs` and `xfs_growfs`, with the libinih and
liburcu libraries they link and each package's copyright file, copied in
outside dpkg; the build runs both tools in the root.
It includes no bootstrap init or transport service.

The manifest separates recipe identity (the os-arch and its source files),
raw root digest and compressed
artifact digest. Filesystem bytes are not claimed to be bit-identical
across builds. The archive filename contains its full SHA-256.
Host tool versions are recorded. Build inputs move together in reviewed
release work; never rehash an existing version. BuildKit uses the existing
stable-release/seven-day publisher-digest policy.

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
digest=e39424f4e0d84c7b6b48ae646e839a2777caa17737eaf28f820cad9133b0bdac
printf '%s  %s\n' "$digest" "$archive" | sha256sum -c -
cache="${XDG_CACHE_HOME:-$HOME/.cache}/pinfold/artifacts/builder/$digest"
mkdir -p "$cache"
install -m 600 "$archive" "$cache/pinfold-builder-darwin-arm64-$digest.tar.gz"
```

See [Pinned artifacts](../docs/spec/operations.md#pinned-artifacts) for how the
CLI acquires, verifies, and installs the bootstrap; remove `darwin-arm64/` to
reinstall after `builder-integrity`. Completed images launch without this
bootstrap.
