# Release builds and pinned installation

## Prepare the version and announcement

Prepare a release PR before creating a tag. Set the package version in `Cargo.toml`
and the root `ntnt` entry in `Cargo.lock`, regenerate the reference docs with that
binary, and write `docs/release-notes/vX.Y.Z.md`. Its first line must be
`# NTNT vX.Y.Z` followed by an optional descriptive title. Keep historical version
references and dependency versions intact. Compare against the last **published**
release, not merely the previous development package version.

Build the versioned file from `docs/release-notes/unreleased.md`, then reset that
file, turn the CHANGELOG's Unreleased section into `## X.Y.Z` below a new empty
Unreleased section, and add the release to the table in `docs/INDEX.md`. The
versioned file is also the GitHub release body, where relative links do not
resolve, so link to documentation with tag-pinned URLs
(`https://github.com/ntntlang/ntnt/blob/vX.Y.Z/...`).

The tag workflow reads the exact versioned file for the GitHub release title/body.
It refuses missing, empty or mismatched headings before publication; GitHub’s
automatically generated change list follows the curated announcement. A development
version bump or a merged preparation PR does not itself create a release.

Review the upgrade guidance, run the ordinary CI and packaging checks, and merge
only after their results are known. Tag/publish as a separate authorized step.
The release job remains tag-push-only: PR builds can upload test artifacts but
cannot publish a release. After tagging, verify the release body, binary versions,
expected assets and checksums rather than treating a pushed tag as a finished release.

For a security release, check each draft advisory’s affected range against the
published tags. Do not mark a development build or an affected release as fixed.
Once the fixed binaries are published and verified, set the first
patched release and verify the metadata before publishing the advisory.

When release preparation changes `docs/AI_AGENT_GUIDE.md`, rebuild the binary and run
`ntnt learn codex` followed by `ntnt learn --check` in an empty temporary directory.
Check the generated `.agents/skills/ntnt/SKILL.md` for the new guidance: the CLI
embeds the guide, so validating the Markdown alone does not test what agents receive.

## Check the release binary against an application

Before tagging, run the optimized candidate from the repository root against
both the whole session fixture and one named case:

```sh
target/release/ntnt intent check examples/session_journey/server.intent --json
target/release/ntnt intent check examples/session_journey/server.intent --case "Send a message"
```

Check the exit status, overall `passed` in JSON and nonzero assertion counts.
The named case must read the message back, not just accept the POST. The CLI
owns the disposable SQLite path. Do not supply a deployed app’s configuration.
For HTTP or storage changes, also run a representative app in an isolated copy
with fresh data on both the previous published binary and the candidate. Build a
Linux candidate on Ubuntu 22.04, as the release workflow does: one built on a
newer system needs a newer glibc and won't start in older base images. Record
intentional differences in the upgrade guidance. Do not replace a running
service as part of the release check.

For route memory changes, measure startup and reloads separately. Run the same
route files and libraries with both binaries, holding the worker count fixed.
Check each response before sampling memory. On Linux, report `Anonymous` from
`/proc/<pid>/smaps_rollup` separately from total RSS. For development reloads,
verify that each edit actually triggered a full setup, not just a page refresh.
Record the initial reading and the edit count with the final reading. Stop a
growing baseline before it exhausts the test container's memory limit.

### Rehearse persistent queue upgrades

Use isolated SQLite, Redis and Valkey stores. With the previous published
binary, enqueue a higher-priority job scheduled well in the future and a
lower-priority job due now in the same band. Stop the producer. Use a silent
`queue.tnt` that only imports and calls `configure_queue` for inspection. The
CLI evaluates that file. Keep worker definitions and startup actions separate.

- **Compatible format:** run `ntnt jobs status queue.tnt` with the candidate.
  Verify that inspection did not change records, then run the candidate worker.
  Check an independent effect log: the due job must run once and the scheduled
  job must stay queued.
- **Incompatible format (0.6.10 to 0.6.11):** on a disposable copy, require the
  candidate's status command, writer and worker to refuse the old queue. Check
  that the records did not change and no job ran. Account for delayed work and
  retries with the old runtime, stop all old writers and save a backup. Even a
  drained queue can contain incompatible history or indexes. Initialize a fresh
  store with the candidate writer, repeat the ordering check there and run a
  tracked batch. Never copy job keys into the new store or add a format marker
  by hand.

For a compatible format, test the handoff in both directions. Let one version
queue the jobs and finish some of them. Stop its writers and workers before
starting the other version on that store. Include delayed jobs, `rate` and
`concurrency`. Keep a higher-priority future job in the same band as a due job.

Count attempts separately from effects. Make one job fail **before** its effect,
confirm it is waiting for a retry, then let the other version finish it. Expect
two attempts and one effect for that job. Check each job ID and final state
against an independent effect log: every due job should complete with one effect,
and the future job should stay scheduled with none. These checks describe this
fixture, not an exactly-once guarantee for arbitrary job bodies.

For rollback, stop the new writers and reconcile their effects. Keep the new
store and matching reader for inspection. Restore the old snapshot separately
and test it with its original binary and configuration. Verify job state and
check the effect log for duplicates. Never mix writer versions or assume that
restoring a queue reverses an external action.

## Unix installer

`install.sh` downloads release binaries for Linux x86-64, Linux ARMv7 hard-float
(`uname -m` = `armv7l`), and macOS ARM64. Windows x64 remains available through
`install.ps1` and the existing Windows release job; the options below are for the
Bash installer only.

```sh
# Latest release (resolved once)
curl -fsSL https://raw.githubusercontent.com/ntntlang/ntnt/main/install.sh | bash

# Explicit release: accepts vX.Y.Z or X.Y.Z
curl -fsSL https://raw.githubusercontent.com/ntntlang/ntnt/main/install.sh \
  | bash -s -- --version v0.5.4 --no-starter-kit

# Equivalent when running a downloaded installer
NTNT_VERSION=v0.5.4 bash install.sh --no-starter-kit
```

The explicit version example illustrates selection, not an assertion that older
releases have every architecture asset. ARMv7 installation requires a release
containing `ntnt-linux-armv7.tar.gz` and its `.sha256` sidecar. Do not move an
existing tag just to add this build recipe. Without `--version` or `NTNT_VERSION`,
the installer resolves GitHub's latest release; the command-line option takes
precedence over the environment variable.

Every binary archive must pass SHA256 verification before extraction. The
candidate must run and report the selected version before replacing an existing
`~/.local/bin/ntnt`. On unsupported architectures, missing assets/checksums,
corruption, or execution failure, installation stops. It does **not** install
Rust, clone/reset a working tree, or silently compile `main`. Build your chosen
tag manually if there is no suitable release binary. Checksums detect corruption;
they are fetched from the same release and are not an independent signature.

Unless `--no-starter-kit` is set, docs/examples/agent guides are fetched from the
**same version tag**. An existing `./ntnt` is never overwritten; starter-kit
failure is nonfatal after a successful binary install. This optional GitHub source
archive is not covered by the binary checksum. The ARM OpenSSL license is retained
at `~/.local/share/licenses/ntnt/LICENSE.openssl`.

## Windows installer

`install.ps1` installs the latest `ntnt-windows-x64.zip` release binary into
`%USERPROFILE%\.local\bin`. As with `install.sh`, the archive must match the
SHA256 in the same release's `ntnt-windows-x64.zip.sha256` sidecar (a single
`<hex>  ntnt-windows-x64.zip` entry; LF or CRLF and either hex case are accepted)
before anything is extracted. The candidate `ntnt.exe` is staged next to the
destination and must run and report the release version (`ntnt X.Y.Z` for tag
`vX.Y.Z`) before it replaces an existing `ntnt.exe`. A missing or malformed
sidecar, a checksum mismatch, an extraction failure, or a binary that does not
run or reports another version stops the installer with exit code 1 and leaves
any existing `ntnt.exe` in place. Checksums detect corruption; they are fetched
from the same release and are not an independent signature. Like `install.sh`,
it has no source fallback: it does **not** install Rust, clone or update a
checkout, or compile code; build your chosen tag manually instead. It does not
yet select a version. Its optional starter kit (docs, examples, agent guides) is
fetched from the **same release tag**, is not covered by the binary checksum,
and is copied into a new `.\ntnt` only; an existing `.\ntnt` is never modified.
`tests/release/test_windows_installer.py` runs the installer offline under
`pwsh` when it is on PATH and skips those tests otherwise.

## ARMv7 build recipe

The separate `armv7` release job uses these pins from
`scripts/release/armv7.env`:

- Target: `armv7-unknown-linux-gnueabihf` (32-bit ARMv7, hard-float GNU/Linux).
- Rust: **1.99.1** (from `rust-toolchain.toml`, mirrored in `scripts/release/armv7.env`); cross: **0.2.5**; Cargo uses `--release --locked`.
- Base image:
  `ghcr.io/cross-rs/armv7-unknown-linux-gnueabihf@sha256:4a08bebb60f08d52c1885b643a768f163c7318c05f91cf119f6c02855ea52699`.
- OpenSSL **3.5.10**, official source archive SHA256
  `809c73022dfbda5dc7c6c6908cb838d59cbbace61c02f4e6b5cbf0b3c456ca03`.

The base image lacks target OpenSSL. `scripts/release/Dockerfile.armv7` builds the
checksum-pinned official source with `linux-armv4`, the ARM hard-float cross
compiler, and `no-shared no-tests`. `OPENSSL_DIR=/opt/openssl-armv7` and
`OPENSSL_STATIC=1` select it without changing NTNT dependencies or `Cargo.lock`.
OpenSSL is statically linked; its Apache-2.0 license, copied from the upstream
`openssl-3.5.10` tag, is included as `LICENSE.openssl` in the release archive.
**System OpenSSL updates do not update this embedded copy.** Security updates
require updating the version/checksum/Dockerfile/license as applicable, rebuilding,
and publishing a new NTNT release.

With Docker, Python 3.11+, the pinned toolchain/target, and cross installed, run:

```sh
bash scripts/release/build-armv7.sh
```

The driver rebuilds the pinned Dockerfile, resolves its local immutable image ID,
and uses that ID for cross-build, ELF inspection and QEMU execution. It uses two
Cargo jobs by default (`CARGO_BUILD_JOBS` can override). It does not publish an
image, push a tag, or publish a release. No privileged container or host binfmt
registration is needed.

The smoke gate directly runs the image's `/usr/local/bin/qemu-arm` with its
`/usr/arm-linux-gnueabihf` loader prefix. It checks `--version`, lints the smoke
fixture, then executes assertions covering interpretation, SQLite, and SHA256.
Each invocation has a 90-second timeout plus a five-second forced-kill grace
period. The container has no network and a read-only checkout. This is executable
smoke coverage, **not** a replacement for the native release tests or a claim that
all ARM functions (network, process creation, hardware) are covered.

ELF checks require ARM hard-float and `/lib/ld-linux-armhf.so.3`, and reject dynamic
`libssl`/`libcrypto` dependencies. The provenance manifest records the actual
`NEEDED` libraries; compatible glibc, loader and libgcc must be provided by the
destination. TLS use also requires system CA certificates. This is not an ARMv6,
musl/Alpine, or 64-bit ARM build. A physical Pi test remains separate from the
repeatable QEMU CI gate.

Artifacts in `dist/`:

- `ntnt-linux-armv7.tar.gz` — executable plus OpenSSL license.
- `ntnt-linux-armv7.tar.gz.sha256` — archive checksum.
- `ntnt-linux-armv7.provenance.json` — source commit, Cargo.lock hash, archive/binary
  hashes, toolchain, cross version, base image digest, actual local build image ID,
  Dockerfile hash, OpenSSL provenance, and ELF dependencies.

The manifest describes provenance; it is not a signed attestation or a claim of
bit-for-bit reproducibility. Packaging refuses dirty tracked source and a release
tag that disagrees with `Cargo.toml`. The existing Linux x64/macOS ARM64/Windows
x64 native jobs are unchanged. Publishing is tag-push-only and waits for all native
builds, docs, ARMv7 build/smoke, and packaging tests; it requires the ARM archive,
checksum and manifest and verifies archive checksums before publication. Pull
requests on packaging/installer paths exercise the jobs without publishing.

## Fast, offline fixture checks

Requires Python 3.11+ and PyYAML 6.0.3 (install in a virtualenv if needed):

```sh
python3 -m unittest discover -s tests/release -v
(for script in install.sh scripts/release/*.sh; do bash -n "$script" || exit 1; done)
```

These use mock download/uname commands and temporary homes, local fixture
archives, and an isolated fixture git repository. They never install NTNT into the
user's real home, perform a real download, build the runtime, or publish anything.
Passing them does not establish that a new cross-build or physical-Pi run passed;
those need their own execution evidence.
