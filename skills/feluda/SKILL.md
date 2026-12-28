---
name: feluda
description: >
  License compliance check with feluda. Proactively invoke this skill whenever:
  (1) a dependency manifest is added or modified in the diff — Cargo.toml,
  package.json, go.mod, requirements.txt, pyproject.toml, pom.xml, build.gradle,
  Gemfile, composer.json, or similar; (2) the user is about to commit or push and
  dependency files appear in the staged changes; (3) the user asks to "check
  licenses", "audit dependencies", "is X license safe to use", or "will this dep
  cause legal issues"; (4) the user adds a new package via cargo add, npm install,
  pip install, go get, etc.; (5) a Dockerfile, Containerfile or compose file
  changes base image or installs OS packages; (6) the user asks what is inside a
  container image, a root filesystem or an SBOM they already have. Always run this
  before confirming a commit that introduces new third-party dependencies.
allowed-tools: Bash Glob Grep Read
---

# Feluda: License Compliance Skill

[Feluda](https://github.com/anistark/feluda) is a fast, local dependency license
scanner that flags GPL, AGPL, and other restrictive or incompatible licenses before
they land in a commit. This skill runs it automatically and surfaces results inline.

---

## Step 1 — Verify feluda is installed

```bash
feluda --version 2>/dev/null || echo "FELUDA_NOT_INSTALLED"
```

If the output contains `FELUDA_NOT_INSTALLED`, stop and tell the user:

> **feluda is not installed.** Install it with one of:
>
> ```sh
> cargo install feluda          # via Rust (any OS)
> brew install feluda            # via Homebrew (macOS/Linux)
> ```
>
> Or download a binary from https://github.com/anistark/feluda/releases
>
> Once installed, re-run this check.

---

## Step 2 — Identify changed dependency files

Run in parallel to see what changed:

```bash
git diff --cached --name-only 2>/dev/null
git diff HEAD --name-only 2>/dev/null
```

Trigger a full feluda scan if any of these appear:

| Ecosystem | Files |
|-----------|-------|
| Rust | `Cargo.toml`, `Cargo.lock` |
| Node.js | `package.json`, `package-lock.json`, `yarn.lock`, `pnpm-lock.yaml`, `bun.lockb` |
| Go | `go.mod`, `go.sum` |
| Python | `requirements.txt`, `pyproject.toml`, `Pipfile.lock`, `pip_freeze.txt` |
| Java | `pom.xml`, `build.gradle`, `build.gradle.kts` |
| .NET | `*.csproj`, `*.fsproj`, `*.vbproj`, `*.slnx` |
| Ruby | `Gemfile`, `Gemfile.lock` |
| PHP | `composer.json`, `composer.lock` |
| C/C++ | `vcpkg.json`, `conanfile.txt`, `CMakeLists.txt` |
| R | `DESCRIPTION`, `renv.lock` |
| Julia | `Project.toml`, `Manifest.toml` |
| Containers | `Dockerfile`, `Containerfile`, `docker-compose.yml` |
| SBOM | `*.spdx.json`, `*.cdx.json`, `bom.json` |

The container and SBOM rows are scanned differently from the rest: see Step 4.

If the user explicitly asked for a license check, skip this step and go straight to
Step 3 regardless of the diff.

If no dependency files appear in the diff and the user has not explicitly asked, say:

> No dependency changes detected in the current diff. Skipping feluda scan.
> Run `feluda` manually for a full project scan.

---

## Step 3 — Run feluda

Run from the project root. Start with the focused scan:

```bash
feluda --restrictive 2>&1; echo "FELUDA_EXIT:$?"
```

`--restrictive` filters to only licenses that are likely to cause issues (GPL, AGPL,
SSPL, BUSL, CC-BY-NC, etc.) — the most actionable output for a pre-commit check.

For a full scan of all dependencies and licenses (when the user asks for a complete
audit), run:

```bash
feluda --verbose 2>&1
```

If the project has a `.feluda.toml`, feluda reads it automatically — no extra
flags needed for configured restrictions or ignores.

For monorepos or specific subdirectories:

```bash
feluda --path ./packages/my-lib --restrictive 2>&1; echo "FELUDA_EXIT:$?"
```

---

## Step 4 — Scanning something other than a project tree

A manifest scan covers what the project declares. What an image or an installed
tree actually ships is a different question, and feluda answers it from the same
binary. Use these when the diff touches a Dockerfile, or when the user asks about
an image, a rootfs or an existing SBOM.

**An installed tree or an extracted root filesystem:**

```bash
feluda --filesystem ./rootfs --restrictive 2>&1; echo "FELUDA_EXIT:$?"
```

Reads the apk, dpkg and rpm databases (sqlite, ndb and Berkeley DB alike), installed
Python and Node artifacts, and the build info in every Go binary, so a distroless Go
image still reports its modules.

**A container image, with no registry and no daemon in the loop:**

```bash
docker save app:latest > app.tar
feluda --image-archive app.tar --restrictive 2>&1; echo "FELUDA_EXIT:$?"
```

Takes a `docker save` tarball or an OCI layout, squashes the layers itself and
catalogs the result. A multi platform archive needs a choice:

```bash
feluda --image-archive app.tar --platform linux/arm64 --restrictive
```

**An SBOM another tool produced:**

```bash
syft nginx:latest -o spdx-json | feluda --sbom-input - --restrictive
```

`-` reads stdin. This is also the fallback for a package format feluda does not
read, such as an installed Ruby gemspec or jar manifest.

### One error to explain rather than retry

| Error | What it means | What to do |
|-------|---------------|------------|
| The scan stops and lists the images in the archive | A multi platform archive with no `--platform` | Re-run with `--platform os/arch`, picking from the list it printed |

It is not a bug to work around. Feluda stops instead of reporting nothing, so a
machine full of packages never reads as a clean scan.

---

## Step 5 — Interpret and surface the results

Parse the exit code from `FELUDA_EXIT:N`.

If the output has a line starting with `❌ Could not read dependencies from`, the
check is incomplete, whatever the exit code. Name the file and the reason, and
don't report an all clear.

### Exit 0 — all clear

> ✓ feluda: no restrictive licenses found.

If the output mentions dependencies with **unknown** licenses, add:

> Note: some dependencies have unresolved licenses. Set `GITHUB_TOKEN` in your
> environment for higher API rate limits, which helps feluda resolve more unknowns.

### Exit 1 — restrictive or incompatible licenses found

Extract the flagged packages from the output and present them clearly:

> ⚠ feluda found license issues in the current dependencies:
>
> | Package | License | Why it matters |
> |---------|---------|----------------|
> | `some-lib@1.2.0` | GPL-3.0 | Copyleft — any distribution requires source disclosure |
> | `other-lib@3.0.0` | AGPL-3.0 | Network copyleft — source disclosure required even for SaaS |
>
> **Options before committing:**
> 1. Find a MIT/Apache-2.0 alternative for the flagged packages.
> 2. If the dep is intentional, add it to `.feluda.toml`:
>    ```toml
>    [licenses]
>    ignore = ["GPL-3.0"]
>    ```
> 3. Run `feluda --verbose` for full compatibility details and OSI status.

---

## Step 6 — Pre-commit hook guidance

If this is the first time a license issue has been found in this project, suggest
setting up automatic enforcement:

> To catch license issues automatically before every commit, run:
>
> ```sh
> feluda init
> ```
>
> This creates `.feluda.toml` (project config) and adds a `feluda` hook to
> `.pre-commit-config.yaml`. After that, `git commit` will refuse if restrictive
> licenses are present.

---

## Quick reference

```sh
feluda                           # Full scan, all licenses
feluda --restrictive             # Only restrictive licenses (pre-commit focus)
feluda --incompatible            # Only licenses incompatible with your project
feluda --project-license MIT     # Check compatibility against a specific license
feluda --fail-on-restrictive     # Exit 1 if any restrictive found (CI gate)
feluda --json                    # Machine-readable JSON output
feluda --verbose                 # OSI status, compatibility matrix, full details
feluda --path ./sub/dir          # Scan a specific subdirectory
feluda --gist                    # Concise summary instead of the full table
feluda --osi not-approved        # Filter by OSI approval status
feluda generate                  # Generate NOTICE / THIRD_PARTY_LICENSES file
feluda sbom                      # Generate SPDX or CycloneDX SBOM
feluda init                      # Set up .feluda.toml + pre-commit hook
feluda watch                     # Re-scan whenever a dependency file changes
feluda cache --clear             # Clear the GitHub license data cache
```

Other scan sources, all of which take the filters above:

```sh
feluda --filesystem ./rootfs             # An installed tree or extracted rootfs
feluda --image-archive app.tar           # A docker save tarball or OCI layout
feluda --image-archive app.tar --platform linux/arm64   # Pick one image out of a multi platform archive
feluda --sbom-input bom.json             # An existing SPDX (JSON, tag:value, 3.0) or CycloneDX (JSON, XML) document ('-' for stdin)
feluda --sbom-input bom.json --sbom-enriched out.json   # Write it back out with resolved licenses
feluda sbom spdx --image-archive app.tar --output app.spdx.json   # SBOM straight from an image
```

CI gates:

```sh
feluda --ci-format github --fail-on-restrictive    # github, jenkins or sarif
feluda --ci-format sarif --output-file feluda.sarif
feluda --no-clearlydefined                         # Skip the ClearlyDefined lookup
```
