# Releasing DiskDB

A release is a tag `v<version>` on `main`. Pushing the tag makes the [release workflow](.github/workflows/release.yml) build the Linux binaries and publish a GitHub release with them. Nothing is published from a developer's machine.

## Version numbers

The version is the `version` field of `Cargo.toml`, in [Semantic Versioning](https://semver.org/) form (`MAJOR.MINOR.PATCH`), and the tag is that version with a `v` in front: version `3.0.0`, tag `v3.0.0`. The release workflow refuses a tag that does not match `Cargo.toml`.

From 3.0.0 on:

- raise **MAJOR** for a release that is not compatible with the one before it: it changes or removes the reply to a request an earlier release accepted, changes a default in a way an operator must act on, or cannot open a database the earlier release wrote, or writes one the earlier release cannot open in the storage format it was using;
- raise **MINOR** for a release that adds commands, settings or a storage format and leaves what existed as it was;
- raise **PATCH** for a release with fixes only.

A version with a suffix (`3.1.0-rc.1`) is published as a pre-release.

The only earlier release is the tag `v2.0` of June 2025, whose `Cargo.toml` says 0.1.0; it predates this scheme. The major version 3 continues from it. See the end of [CHANGELOG.md](CHANGELOG.md).

Version 3.0.0 itself is prepared but not tagged: `Cargo.toml`, `Cargo.lock`, the `Makefile`, the Python client and `CHANGELOG.md` already say 3.0.0. For that release, steps 1 and 2 of "Cutting the release" come down to adding late changes to the `## [3.0.0]` section and setting the date in its heading to the day of the release.

## Before the release

1. `main` is green: the [CI workflow](.github/workflows/ci.yml) passed for the commit you are about to tag, including its `Soak` and `Docker` jobs.
2. Every change that a user can notice is in the `Unreleased` section of `CHANGELOG.md`, and everything a user must do or know before replacing a running server is under its **Upgrade notes**. The README section "Behaviour changes" and the changelog must say the same.

## Cutting the release

1. Set the new version in `Cargo.toml`, then run `cargo build` so that `Cargo.lock` records it. Update `VERSION` in the `Makefile`, the version badge and status line at the top of `README.md`, and `version` in `clients/python/setup.py` and `__version__` in `clients/python/diskdb/__init__.py`, which follow the server's version.
2. In `CHANGELOG.md`, rename `## [Unreleased]` to `## [<version>] - <YYYY-MM-DD>` with the date of the release day (the scripts check that the section exists, not its date, so check the date yourself), put a new empty `## [Unreleased]` above it, and update the links at the end of the file:

   ```
   [Unreleased]: https://github.com/transybao1393/DiskDB/compare/v<version>...HEAD
   [<version>]: https://github.com/transybao1393/DiskDB/compare/<previous tag>...v<version>
   ```

3. Check the result the way the workflow will:

   ```bash
   scripts/release/check-version.sh v<version>        # prints the version, exit status 0
   scripts/release/changelog-section.sh <version>     # prints what becomes the release notes
   ```

4. Commit (`Release <version>`), push to `main`, and wait for CI to pass on that commit.
5. Tag that commit and push the tag:

   ```bash
   git tag -a v<version> -m "DiskDB <version>"
   git push origin v<version>
   ```

## What the workflows do

On every push to `main` and on pull requests, **CI** (`ci.yml`):

- `Linux`: builds and tests on x86_64 and aarch64, runs the Python client tests, and keeps the binary as a workflow artifact;
- `Soak`: runs `scripts/soak/run.sh` against that binary on both architectures for about five minutes: load from 12 clients with every read verified, five `SIGKILL`s under load, a `SIGTERM` under load that must exit with status 0, connection churn, `BACKUP`, and `diskdb check` on the database and the backup;
- `Docker`: builds the image from `dockerfile` on both architectures and runs `scripts/docker/smoke-test.sh` on it: the container refuses to start without a password, serves requests from outside, reports healthy, stops with exit status 0 on `docker stop`, serves the same data from the same volume again, and passes `diskdb check`.

On a tag `v*`, **Release** (`release.yml`):

1. `Check tag and changelog`: stops if the tag is not `v` + the `Cargo.toml` version, if `Cargo.lock` disagrees, or if `CHANGELOG.md` has no section for the version.
2. `Build`: builds the release binary on Ubuntu 24.04 for x86_64 and aarch64 without a build cache and with `DISKDB_PORTABLE=1`, starts it, checks that it answers `PING` and exits with status 0 on `SIGTERM`, and packages `diskdb-<version>-linux-<arch>.tar.gz` (the binary, `LICENSE`, `README.md`, `CHANGELOG.md`) with a `.sha256` file.
3. `Publish GitHub release`: verifies the checksums, writes `SHA256SUMS`, and creates the GitHub release for the tag with the version's changelog section as its notes and the two archives and `SHA256SUMS` attached.

The workflow uses only the repository's `GITHUB_TOKEN`. It has read access everywhere except in the publishing job, which has `contents: write` to create the release. It does not push a Docker image to any registry and does not build macOS binaries.

The release workflow does not run the test suite, the soak test or the Docker smoke test again: that is why step 4 above waits for CI on the commit before it is tagged.

## If something goes wrong

- **The workflow fails before `Publish`.** Nothing was published. Fix the problem on `main`, delete the tag (`git push origin :refs/tags/v<version>`, `git tag -d v<version>`), and tag the fixed commit.
- **A published release is bad.** Do not move or reuse its tag. Mark the release as a pre-release or delete it on GitHub, say so in `CHANGELOG.md`, and publish a new PATCH version.

## Running the checks by hand

```bash
# Soak test against a local build (needs Python with redis-py); about four minutes.
cargo build --release
SOAK_PYTHON=/path/to/venv/bin/python scripts/soak/run.sh

# Docker image (needs docker and redis-cli).
docker build -f dockerfile -t diskdb:local .
scripts/docker/smoke-test.sh diskdb:local
```

Both scripts describe their settings and what they check at the top of the file.
