# Skip ext4 root conversion for intermediate build stages (2026-12-11)

Measured on `v0.21.0` (`7547d0e2`) vs `perf/skip-intermediate-ext4-convert`
with a 4-stage `pinfold build`: `base` -> `default` -> project stage
(`FROM localhost/pinfold/profile-default:latest` + 256 MiB file) ->
`agents`. Both runs used a warm BuildKit cache (`builder/`) and an empty
`$XDG_CACHE_HOME/pinfold/images/` directory to isolate conversion and
publication cost.

## Measurements

| | Before (`v0.21.0`) | After | Delta |
|---|---|---|---|
| Warm-cache 4-stage `pinfold build` wall time | 56.97 s | 43.06 s | -13.91 s (-24.4%) |
| `$XDG_CACHE_HOME/pinfold/images/` size | 3,504,652 KiB | 2,691,380 KiB | -813,272 KiB (-794.2 MiB) |
| Converted `.ext4` roots | 4 (`base`, `default`, `project`, `agents`) | 2 (`base`, `agents`) | -2 intermediate roots |

### Per-stage `.ext4` sizes (`images/*/*.ext4`)

| Stage | Before | After |
|---|---|---|
| `base` | 276,422,656 B (264 MiB) | 276,422,656 B (264 MiB) |
| `default` | 276,450,304 B (264 MiB) | skipped (OCI layout only) |
| `project` | 571,735,040 B (545 MiB) | skipped (OCI layout only) |
| `agents` | 1,687,555,072 B (1.6 GiB) | 1,687,564,288 B (1.6 GiB) |

## Verification

- `pinfold -- true` booted the built `agents` image and exited 0.
- `pinfold box up` against the unconverted intermediate stage
  (`localhost/pinfold/profile-default:latest`) refused with
  `image-missing: image has no runnable root; rebuild with pinfold build or pinfold image build`.
- `cargo fmt --check`, `cargo clippy --all-targets --locked -- -D warnings`,
  and `cargo test -p e2e --locked` passed on Apple silicon macOS.
