# AGENTS.md — AI Coding Agent Instructions for Feluda

> Instructions for Claude Code, pi, Cursor, Copilot, and other AI coding agents working on this project.

---

## Project Overview

**Feluda** is a Rust-based CLI tool that analyzes project dependencies, identifies their licenses, and flags any that restrict personal or commercial usage or are incompatible with your project's license.

- **Repository:** https://github.com/anistark/feluda
- **Crate:** https://crates.io/crates/feluda
- **Docs:** https://feluda.readthedocs.io
- **License:** MIT
- **Minimum Rust Version:** 1.88
- **Recommended Rust Version:** Latest stable

---

## ⚠️ Core Concepts — Read This First

### What Feluda Does

Feluda scans a project's dependency files, resolves each dependency's license (from local files or the GitHub API), and produces a report. It supports **eleven language ecosystems**, multiple output formats, SBOM generation, and CI/CD integration.

### The Analysis Pipeline

```
User invokes feluda [--path ./project] [--language rust] [flags...]
        ↓
src/parser.rs — discover project files, detect language(s)
        ↓
src/languages/<lang>.rs — parse dependency manifest, resolve licenses
        ↓ (local file check first, then GitHub API fallback)
src/source_scan.rs + src/vendor_scan.rs — findings no manifest records
        ↓
   ── or, with --sbom-input, all of the above is replaced by ──
src/sbom/ingest.rs — read an SPDX/CycloneDX document (src/sbom/input.rs detects
                     JSON, tag:value, SPDX 3.0 JSON-LD or CycloneDX XML), map components
                     onto LicenseInfo by PURL, resolve NOASSERTION from registries
        ↓
   ── or, with --filesystem, all of the above is replaced by ──
src/filesystem/ — catalog what a root filesystem has installed: OS packages from
                  apk's installed database, dpkg's status + copyright files and
                  rpm's sqlite, ndb or Berkeley DB header store, plus installed language artifacts
                  (site-packages, node_modules, Go binary build info)
        ↓
   ── or, with --image-archive, the filesystem scan runs over an image ──
src/image/ — read a docker save tarball or an OCI layout, pick the platform,
             squash the layers (whiteouts included) into a temp dir, then hand
             that tree to src/filesystem/ exactly as --filesystem would
        ↓
src/spdx.rs + src/licenses.rs — registry wording ("Apache License, Version 2.0",
                        "GPL (>= 2)") becomes the SPDX expression it names; the wording
                        is kept in stated_license
        ↓
src/clearlydefined.rs — last resort for findings still unresolved: batch-ask
                        ClearlyDefined by package coordinate, then reclassify
        ↓
src/licenses.rs — enrich with compatibility, OSI status, restrictiveness
        ↓
src/reporter.rs — format output (text/JSON/YAML/CI/gist)
   or src/table.rs — TUI mode (ratatui)
   or src/generate.rs — NOTICE/THIRD_PARTY_LICENSES files
   or src/sbom/ — SPDX/CycloneDX generation
```

### Language Ecosystems

| Language | Manifest File(s) | Parser Module | Local License Detection |
|----------|-------------------|---------------|------------------------|
| **Rust** | `Cargo.toml` | `src/languages/rust.rs` | `Cargo.toml` license field |
| **Node.js** | `package.json`, `pnpm-lock.yaml` | `src/languages/node.rs` | `node_modules/.pnpm/<name>@<version>` store entry, then `node_modules/*/LICENSE` files; unresolved packages go to the registry from `npm config ls --json` over HTTP, then `npm view`, then the public registry only when the config could not be read and `npm view` also failed |
| **Go** | `go.mod`, `go.work` | `src/languages/go.rs` | — |
| **Python** | `requirements.txt`, `Pipfile.lock`, `pip_freeze.txt`, `pyproject.toml` | `src/languages/python.rs` | — (dependencies resolved by `uv` when it is on `PATH`) |
| **C** | `configure.ac`, `configure.in`, `Makefile` | `src/languages/c.rs` | — |
| **C++** | `vcpkg.json`, `conanfile.txt`, `conanfile.py`, `CMakeLists.txt`, `MODULE.bazel` | `src/languages/cpp.rs` | — (Conan licenses come from the package's recipe on Conan Center: `[conan] endpoint`, `FELUDA_CONAN_ENDPOINT`) |
| **R** | `DESCRIPTION`, `renv.lock` | `src/languages/r.rs` | `License` field of the installed package's `DESCRIPTION` under the R libraries (`.libPaths()`, `R_LIBS_USER`, `R_LIBS`, `R_LIBS_SITE`); its license file only when that field is missing or is just `file LICENSE`, since that file often holds the license of bundled code |
| **.NET** | `.csproj`, `.fsproj`, `.vbproj`, `.slnx` | `src/languages/dotnet.rs` | — |
| **Java** | `pom.xml`, `build.gradle`, `build.gradle.kts` | `src/languages/java.rs` | `<licenses>` in the local POM chain, parents included, under `MAVEN_REPO_LOCAL` or `~/.m2/repository`; then the license file bundled in the jar next to it; then the registry (`[maven] endpoint`, `FELUDA_MAVEN_ENDPOINT`). `feluda watch` clears those caches before each pass |
| **Ruby** | `Gemfile.lock`, `Gemfile` | `src/languages/ruby.rs` | License file in installed gems (`gem env gempath`, `GEM_HOME`) |
| **Julia** | `Project.toml`, `JuliaProject.toml` (resolved through `Manifest.toml`, `JuliaManifest.toml` or `Manifest-vX.Y.toml`) | `src/languages/julia.rs` | License file in the installed package under the depots (`JULIA_DEPOT_PATH` or `~/.julia`, `packages/<Name>/<slug>` as `Base.version_slug` computes it); standard libraries from the Julia installation. Not installed: the package server tarball for the tree hash (`JULIA_PKG_SERVER`), then GitHub. JLL packages are `Unknown` |

### Critical Rules

1. **Local-first license resolution.** Feluda checks local files before making network requests. The `--no-local` flag overrides this. Respect this order in all language parsers. ClearlyDefined comes last, after everything else has failed — never make it a first choice.

2. **GitHub API rate limits matter.** Unauthenticated: 60 req/hr. Authenticated (`--github-token`): 5,000 req/hr. Never make unnecessary API calls. Use the cache system (`src/cache.rs`).

3. **License compatibility is configurable.** The compatibility matrix lives in `config/license_compatibility.toml`. User overrides come from `.feluda.toml` and environment variables. Don't hardcode compatibility rules.

4. **Configuration precedence:** Environment variables > `.feluda.toml` > defaults. This is handled by `figment` in `src/config.rs`. Don't bypass this chain. The one exception is where `feluda update` reads releases from, which is environment only on purpose (see the self update pattern below).

5. **Each language parser is self-contained.** A language module in `src/languages/` handles discovery, parsing, and license resolution for its ecosystem. Don't add cross-language coupling.

6. **Error types live in `src/debug.rs`.** All custom errors use `FeludaError` (thiserror-based). Add new variants there, not in individual modules.

---

## After Every Set of Changes

After completing any set of changes, **always** run these in order:

1. **`just format`** — Format all Rust code.
2. **`just lint`** — Run clippy (zero warnings enforced) and rustfmt check.
3. **`just test`** — Run the full test suite.

For a full CI-equivalent check:

4. **`just test-ci`** — Runs format-check → clippy → test (mirrors GitHub Actions).

Do not consider a change complete until all of the above pass cleanly.

### Additional Housekeeping

- **Prefer `just` commands** over raw `cargo` commands. The justfile handles sequencing correctly.
- **Prompt the user if `AGENTS.md` needs updating.** If your changes alter architecture, CLI commands, language support, key file locations, or behavioural conventions, tell the user: *"This change may require an update to AGENTS.md — would you like me to update it?"*

### Planning Documents

- **Check `plan/` for active plans** when a related task is mentioned. Files like `plan/ROADMAP.md` and `plan/*_IMPLEMENTATION.md` contain detailed implementation plans, checklists, and phase tracking.
- **`plan/` is for local planning only.** It is gitignored — never commit it. Use it to understand context, track progress, and follow implementation checklists.
- **Create new planning docs here** when scoping features or multi-step work (e.g., `plan/NEW_LANG_SWIFT.md`, `plan/SBOM_V2.md`). Keep them focused — one doc per initiative.

### Git Discipline

- **Do not run `git add` or `git commit` unless the user explicitly asks.** Stage and commit only on direct request.
- **When the user asks to commit**, review all staged/unstaged changes and prepare:
  - A **brief title** following conventional commits (`feat:`, `fix:`, `chore:`, etc.)
  - A **detailed description** summarizing what changed and why

---

## Architecture

Feluda is a single Rust binary with a Sphinx documentation site:

| Component | Language | Location | Purpose |
|-----------|----------|----------|---------|
| **Core CLI** | Rust | `src/` | CLI, parsing, analysis, reporting |
| **License Matrix** | TOML | `config/` | License compatibility rules |
| **Documentation** | Sphinx (RST) | `docs/` | User-facing documentation |
| **Examples** | Multi-language | `examples/` | Test projects for each supported language |
| **Benchmarks** | Bash + Python | `bench/` | Timing harness, pinned corpus and results behind the Performance docs page |
| **GitHub Action** | YAML | `action.yml` | CI/CD integration for GitHub |
| **Claude Code Skill** | Markdown | `skills/feluda/SKILL.md` | Publishable skill for license checks in any project |

### Source Layout (`src/`)

```
src/
├── main.rs              # Entry point, command dispatch, CheckConfig
├── cli.rs               # CLI argument parsing (clap derive), LoadingIndicator
├── command.rs           # Every external command: deadlines from [timeouts], give-up per command
├── debug.rs             # FeludaError enum, FeludaResult, debug logging
├── config.rs            # .feluda.toml + env var config (figment)
├── parser.rs            # Project discovery, language detection, parse coordination
├── manifest.rs          # Which files count as manifests/lockfiles, shared by scanner and watch
├── unreadable.rs        # Manifests/lockfiles a scan could not read: stderr lines, exit code
├── init.rs              # `feluda init`: write .feluda.toml and .pre-commit-config.yaml
├── watch.rs             # `feluda watch`: re-scan when a dependency file changes
├── self_update.rs       # `feluda update` / `upgrade`: detect the install method, pick a release, run its tool
├── spdx.rs              # SPDX expression parsing and evaluation (OR / AND / WITH), SPDX license list lookup, registry wording to SPDX expression
├── licenses.rs          # License analysis, compatibility, OSI status, GitHub API
├── source_scan.rs       # Own-source license header findings (default scan)
├── vendor_scan.rs       # Vendored/unmanaged dependency findings (default scan)
├── clearlydefined.rs    # Last-resort license lookup for unresolved findings
├── cache.rs             # GitHub/OSI license tables + ClearlyDefined answer caching
├── http_stats.rs        # Every HTTP request: shared client builder ([timeouts]), per host give-up, FELUDA_REQUEST_STATS tally
├── reporter.rs          # Text/JSON/YAML/CI/gist output formatting
├── table.rs             # TUI mode (ratatui)
├── generate.rs          # NOTICE / THIRD_PARTY_LICENSES file generation
├── purl.rs              # Ecosystem identity, PURL building and parsing
├── utils.rs             # Git clone, path utilities
├── progress.rs          # Progress display utilities
├── filesystem/
│   ├── mod.rs           # --filesystem: catalog what a tree has installed
│   ├── apk.rs           # Alpine: /lib/apk/db/installed
│   ├── dpkg.rs          # Debian/Ubuntu: /var/lib/dpkg/status
│   ├── copyright.rs     # DEP-5 parsing, Debian short name → SPDX, pre-DEP-5 GNU grant sentences
│   ├── deb822.rs        # Shared stanza parser for dpkg's file formats
│   ├── rpm/
│   │   ├── mod.rs       # Fedora/RHEL: /var/lib/rpm, backend detection
│   │   ├── sqlite.rs    # Read-only SQLite b-tree reader (no C dependency)
│   │   ├── ndb.rs       # SUSE: rpm's own Packages.db slot and blob store
│   │   ├── bdb.rs       # RHEL 8: Berkeley DB hash pages and their overflow chains
│   │   ├── header.rs    # rpm header blob: tags, values, file list
│   │   └── license.rs   # Fedora legacy license short name → SPDX
│   └── artifacts/
│       ├── mod.rs       # Tree walk for installed artifacts, OS-ownership filter
│       ├── python.rs    # *.dist-info/METADATA, *.egg-info/PKG-INFO
│       ├── node.rs      # package.json inside node_modules
│       ├── go.rs        # go:buildinfo blob in compiled Go binaries
│       └── exe.rs       # ELF/Mach-O/PE: data segment and virtual address mapping
├── image/
│   ├── mod.rs           # --image-archive: squash an image, then scan_tree over it
│   ├── store.rs         # OCI layout dir or tar file as one blob store; compression sniffing
│   ├── manifest.rs      # index.json / manifest.json, platform selection
│   └── layers.rs        # Layer extraction, whiteouts, inside-root checks
├── languages/
│   ├── mod.rs           # Language enum, LanguageParser trait, file patterns
│   ├── rust.rs          # Rust/Cargo dependency analysis
│   ├── node.rs          # Node.js/npm/pnpm/yarn/bun dependency analysis
│   ├── go.rs            # Go module dependency analysis
│   ├── java.rs          # Java Maven/Gradle dependency analysis (POMs read with quick-xml)
│   ├── python.rs        # Python dependency analysis
│   ├── c.rs             # C dependency analysis
│   ├── cpp.rs           # C++ dependency analysis
│   ├── r.rs             # R dependency analysis
│   ├── ruby.rs          # Ruby Bundler dependency analysis
│   ├── julia.rs         # Julia Pkg manifest analysis
│   └── dotnet.rs        # .NET dependency analysis
└── sbom/
    ├── mod.rs           # SBOM command handler, JSON format detection, spec version and SpdxFormat types
    ├── input.rs         # Read any supported serialization into its family's JSON shape
    ├── ingest.rs        # --sbom-input: read SPDX/CycloneDX as a scan source, enriched copy
    ├── spdx.rs          # SPDX 2.3 (default), 2.2 and 3.0 generation from one model
    ├── spdx3.rs         # SPDX 3.0 JSON-LD: read into the 2.x shape, enrich, write
    ├── tagvalue.rs      # SPDX 2.x tag:value: read, patch in place, write
    ├── cyclonedx.rs     # CycloneDX 1.6 (default), 1.4, 1.5 and 1.7 generation
    ├── cyclonedx_xml.rs # CycloneDX XML: read into the JSON shape, splice licenses in place, write
    └── validate/
        ├── mod.rs       # Validation command handler
        ├── parser.rs    # SBOM file parsing
        ├── spdx_validator.rs    # SPDX 2.x validation rules (JSON and tag:value)
        ├── spdx3_validator.rs   # SPDX 3.0 graph checks
        ├── cyclonedx_validator.rs  # CycloneDX validation rules (JSON and XML)
        └── reporter.rs  # Validation report formatting
```

### Key Architectural Patterns

- **Language detection via file patterns.** `src/languages/mod.rs` defines `Language::from_file_name()` which maps manifest filenames to language variants. `src/parser.rs` scans the project root for these files.
- **Parallel analysis.** Multiple project roots are analyzed in parallel using `rayon`.
- **License lookups share one bounded pool.** Go, Python, .NET, R, C, C++ and Julia run their per dependency lookups inside `languages::with_lookup_pool(config, || deps.into_par_iter()...collect())`, a dedicated rayon pool sized by `[dependencies] concurrency` (default 8, 1 to 64, `FELUDA_DEPENDENCIES_CONCURRENCY`). It is one pool for the process, built from the first config that asks, so the cap holds across every project root rather than multiplying by them. `collect` keeps the input order, so the analyzer's dependency list has to be deterministic: sort anything that comes out of a `HashMap` (the Go graph and the PyPI crawl are). Rust, Node, Java and Ruby still use the global pool. Anything that is the same for the whole list (`go env GOMODCACHE`, the site-packages listing, `Rscript`'s library paths) is computed once before the pool and passed to an internal variant (`fetch_license_for_go_module`, `fetch_license_for_python_package`, `fetch_license_for_r_package`); the public per package function `resolve_license_for` calls keeps computing it itself. HTTP clients are process-wide `OnceLock`s (`pkgsite_client`, `nuget_client`, the one in `http_stats::get`), so lookups reuse connections. A `go.work` resolves each member's graph, merges them, and looks every module up once. Default 8 took a cold scan of the 100 module Go rung from 170 s to 21 s with no 429s from pkg.go.dev; raise it only against `FELUDA_REQUEST_STATS` tallies.
- **Three-tier license resolution.** Local files are checked first (e.g., `node_modules/*/LICENSE`, `Cargo.toml` license field), then the ecosystem's registry or the GitHub API, then ClearlyDefined for whatever is still unresolved. The `--no-local` flag skips the first tier (each analyzer takes it as `no_local` and has to pass it down to its lookup), `--no-clearlydefined` skips the last.
- **Four ways in, one pipeline.** The manifest scan, `--sbom-input`, `--filesystem` and `--image-archive` all produce a `Vec<LicenseInfo>`; everything downstream (compatibility, filters, reports, exit codes) is shared. A package's identity is its `Ecosystem` + PURL without qualifiers (`src/purl.rs`), which is what lets findings from different ecosystems coexist in one report. Sources that build findings themselves rather than through a language analyzer finish with `licenses::classify_findings`, so restrictiveness and OSI status are decided identically whatever discovered the package. Every source then runs `licenses::normalize_findings`, described next.
- **Registry wording becomes an SPDX expression once, where findings are final.** Maven, CRAN, PyPI and NuGet state many licenses in words ("Apache License, Version 2.0", `GPL (>= 2)`, `MIT + file LICENSE`), and a title matches nothing downstream: not the GitHub table, the restrictive list, the compatibility matrix or the SPDX list (#295). `spdx::stated_to_expression` answers which expression the words name, or `None` when it cannot tell. It reads listed ids and expressions in any case, SPDX titles from `config/spdx_license_names.txt` (refresh with `just update-spdx-names`, never by hand), families as "family, version, modifier" (`FAMILIES`), BSD by clause count, CRAN's version constraints and `+ file LICENSE` (MIT and BSD only, where the file is the template's copyright holder), a title's short name in parentheses, and choices written with `|`, `/` or "or". Every word of a title has to be accounted for, which is the strictness the substring rules it replaced did not have, and "and" is never read as an operator. A GNU title with no "only" or "or later" gives the bare id (`GPL-3.0`). Wording that leaves the license open (a GNU title with no version, a plain "BSD", "Apache Software License") stays as written; don't add a guess for these. `licenses::normalize_findings` applies it: the wording moves to `LicenseInfo::stated_license` (serialized only when set), the expression goes in `license`, and that finding is reclassified. It runs in `parse_root_with_config` before the ignore filter, in `ingest_sbom` and `scan_filesystem` after `classify_findings`, and in `analyze_dependencies` after the source and vendor scans. A finding that is already an expression is not touched, so a second pass changes nothing. An analyzer returns the registry's wording as it came (the Maven POM tier does) and must not map it itself, or the wording is lost. The tables keyed by bare id (GitHub, OSI, the compatibility matrix) are asked through `spdx::base_id`, so `GPL-2.0-or-later` answers as `GPL-2.0`; the matrix itself has no modified ids. A GNU title with no version has no id but is still restrictive: `spdx::unversioned_gnu_license` names the family for classification only. `spdx::named_beside_license_file` does the same for a CRAN entry that names a license next to its file: `GPL-3 + file LICENSE` and `GPL-3 | file LICENSE` are classified as `GPL-3.0`, and the reported text stays as written (#346). `ignore` and `restrictive` entries match the wording as well as the id, and a `[[licenses.custom]]` id equal to the wording stops the rewrite. `--sbom-enriched` writes only what feluda resolved, so a license the input document stated keeps its wording there. The GitHub table's titles are deliberately not a source: they arrive over the network, and the mapping has to be the same offline. `normalize_license_id` is now a thin wrapper for strings that never become a finding, such as `--project-license "Apache 2.0"`.
- **OS packages carry their distro in the name.** A cataloged package is named `debian/libssl3`, which is what puts the namespace in its PURL (`pkg:deb/debian/libssl3`). This mirrors how maven, npm and golang names already carry their namespace.
- **OS package PURLs match syft's, character for character.** Checked against syft on `debian:12-slim`, `alpine:3.20`, `ubi9-minimal` and `opensuse/leap:15.6`; only rpm's `gpg-pubkey` rows differ, since feluda skips signing keys. The rules that took: rpm's namespace is the vendor (`rpm::vendor` maps `rhel` to `redhat` and `opensuse-*` to `opensuse`) while deb and apk use the `os-release` ID; rpm names keep their case (the purl spec makes them case sensitive, deb and apk names are lowercased); dpkg's `upstream` is `source@version` when `Source:` carries a version; `distro` is the raw ID joined to `VERSION_ID`, then `BUILD_ID`, else the ID alone, with Debian's point release read from `/etc/debian_version`. Change any of these only against a syft run on a real image.
- **PURL qualifiers are output, never identity.** `LicenseInfo::qualifiers` holds what the OS catalogers record (`arch`, `upstream`, plus `distro`, added in `scan_tree`), and `LicenseInfo::purl()` writes them out. Nothing compares them: dedup, caches, `Ecosystem::coordinates` and SPDX identifiers (`SpdxPackage::with_purl` hashes `purl::without_qualifiers`) all work from the bare PURL, since a license belongs to the package and not to one build of it. That is why a package installed for two architectures is one row carrying the first `arch`. rpm keeps rpm's own `epoch:version-release` as its display version, and `Ecosystem::purl_with` moves the epoch into `?epoch=` as the purl spec requires. `parse_purl` keeps the qualifiers it reads, so `--sbom-input` round trips them. Language artifacts get no qualifiers. A new `LicenseInfo` literal needs `qualifiers: Default::default()` and `stated_license: None`.
- **Installed artifacts are deduped by file ownership, never by name.** dpkg's `/var/lib/dpkg/info/*.list`, apk's `F:`/`R:` records and rpm's `DIRNAMES`/`DIRINDEXES`/`BASENAMES` tags say which files belong to which package, so an artifact a distro package already ships is suppressed exactly. The OS catalogers filter those file lists through `filesystem::artifacts::is_artifact_metadata` as they read them, so only the handful of relevant paths are held in memory. Adding a new artifact cataloger means teaching that one function about its metadata file, and the ownership check follows for free. Recognition is two-step: `recognises` judges the path alone (all a file list offers) and `confirms` judges the content (only the walk has a file to open). Go binaries have no telling name, so `go::is_metadata` claims every extensionless or `.exe` path and `exe::is_executable` narrows it to real ELF/Mach-O/PE files by their first four bytes. That is why the owned set holds every extensionless path a package ships, and why dpkg's merged-`/usr` aliases (`/bin/x` recorded, `usr/bin/x` on disk) are remembered both ways.
- **Go build info is read without a Go toolchain or an object-file crate.** `filesystem/artifacts/exe.rs` parses only what `debug/buildinfo` needs from ELF, Mach-O and PE: the data region and a virtual-address-to-file-offset map. `go.rs` searches that region for the `\xff Go buildinf:` header at 16-byte alignment and decodes the strings inline (Go 1.18+) or through pointers (older). Build info carries no license, so every module leaves the cataloger unresolved and goes through `resolve_missing_licenses` to pkg.go.dev, which is where the time goes on a tree holding many Go binaries. `tests/fixtures/go/app` is a synthesised ELF that `go version -m` reads; regenerate it with `FELUDA_WRITE_FIXTURES=1 cargo test` when the builder changes.
- **A Debian copyright file is read four ways, most confident first.** `license_from_copyright` tries the DEP-5 `Files: *` stanza, then the first DEP-5 `License`, then the shared content matcher, then `grant_license` for files that predate DEP-5. The last reads the FSF grant sentence ("under the terms of the GNU General Public License ... either version 2 ... or any later version"), never the `/usr/share/common-licenses/<name>` path, since the GPL files there are unversioned. It reports only when every grant in the file names the same license; an unversioned GNU license or a second one (the FDL for a manual) leaves the package unknown, and a paragraph about the Debian packaging gives way to the software's grant, as `Files: *` beats `Files: debian/*`. On `debian:12-slim` that leaves three unknowns (`libselinux1`, `libtasn1-6`, `libcrypt1`), each licensing parts of the package differently; resolving those would mean picking one license for a mixed package, so don't.
- **The rpm database is read without a SQLite dependency.** `filesystem/rpm/sqlite.rs` is a read-only b-tree reader for the one table rpm keeps headers in. This is deliberate: linking `rusqlite` (bundled) would put a C toolchain in front of every target in `release-binaries.yml`, and the `sqlite3` CLI is not guaranteed on the host. Don't replace it with either. `filesystem/rpm/ndb.rs` reads rpm's own ndb store the same way, and `filesystem/rpm/bdb.rs` reads the Berkeley DB hash database RHEL 8 era images keep, meta page, hash pages and overflow chains included. All three readers hand the same header blobs to `header.rs`, so a new backend is a new storage reader and nothing else. The database is looked for under `var/lib/rpm` and then `usr/lib/sysimage/rpm`, since Fedora 36+ and SUSE keep it under `/usr` with only a symlink at the old path.
- **An image archive is a filesystem that has not been extracted yet.** `src/image/` does nothing a cataloger would recognise: `store.rs` presents an OCI layout directory or a tar file (indexed once by header walk, then read by seeking, so a multi-gigabyte image is streamed) as one blob store; `manifest.rs` reads `index.json` (OCI, nested indexes, buildx attestations dropped) or legacy `manifest.json` and picks one image, refusing to guess between several without `--platform`; `layers.rs` squashes the layers into a `TempDir` and `filesystem::scan_tree` takes it from there. Compression is sniffed from magic bytes, never trusted from media types. The extractor is hand-written rather than `tar::Entry::unpack` for two reasons: modes are never applied (a read-only lower directory would block the next layer), and every write is checked to resolve inside the root *before* any directory is created, so a lower layer's symlink to `/etc` cannot turn a later `etc/passwd` into a write on the host. Whiteouts are collected during the pass and applied against the set of paths that layer wrote, which is the spec's "hides lower layers only" rule without reading the layer twice. zstd goes through a small multi-frame wrapper because `ruzstd::StreamingDecoder` stops at the first frame. There is deliberately no registry client; `docs/source/cli/containers.rst` says why.
- **One SBOM model, written down to the version asked for.** `feluda sbom` builds a single SPDX 2.3 `SpdxDocument`; `generate_spdx_output` adjusts it for 2.2 (the PURL category is `PACKAGE_MANAGER`), writes it as tag:value (`--format tag-value`, `tagvalue::write`) or converts it to a 3.0.1 JSON-LD graph (`spdx3::write`: packages, one expression element per distinct license, `hasDeclaredLicense`/`hasConcludedLicense` relationships, `LicenseRef-` ids mapped to `simplelicensing_SimpleLicensingText`, the data license as an expression element since SHACL rejects a bare listed license IRI there, `NOASSERTION` as no relationship). Both start from `prepare_spdx_document`, so every SPDX output states the same licenses. SPDX 3.0 has no tag:value, so that pair is refused before the scan. The 3.0 writer states `software_sbomType` from `SpdxDocument::sbom_type` (not serialized in 2.x), which `handle_sbom_command` sets to `source` for a project and `analyzed` for a filesystem or image; CycloneDX 1.5+ states the same as `metadata.lifecycles` (`pre-build` / `post-build`, CISA's mapping). CycloneDX is converted from it per version (1.4 writes `metadata.tools` as a plain list and has no lifecycles, 1.6+ adds `acknowledgement`), as JSON or, with `--format xml`, as XML through `cyclonedx_xml::write` in each XSD's element order. A new version is a difference in a writer, never a second model. The version comes from `--spec-version` on `sbom spdx` / `sbom cyclonedx` (or `--spdx-version` / `--cyclonedx-version` on `feluda sbom`), then `[sbom] spdx` / `cyclonedx` in `.feluda.toml` or `FELUDA_SBOM_*`, then the defaults (SPDX 2.3, CycloneDX 1.6, which is what syft, Trivy and cdxgen write); `SpecVersions::resolve` in `src/sbom/mod.rs` settles it. Version values are read from text or numbers, since unquoted TOML and figment env values arrive as floats. Every output version was checked against its official JSON schema; check a writer change the same way (`pyspdxtools -i` for tag:value, `spdx3-validate` for 3.0, which runs SHACL too, `xmllint --schema` with the version's XSD for CycloneDX XML). Ingest (`--sbom-input`) is not tied to these versions: it reads SPDX 2.2/2.3/3.0 and CycloneDX 1.2 to 1.7 alike.
- **Five serializations in, two shapes inside.** `input::read_sbom` detects SPDX JSON, SPDX tag:value (first tag `SPDXVersion:`), SPDX 3.0 JSON-LD (an `@context` naming `spdx.org/rdf/3.`), CycloneDX JSON and CycloneDX XML (a `bom` root in the CycloneDX namespace) from the content, and maps each onto its family's JSON shape, which is all `extract_spdx`, `extract_cyclonedx` and the 2.x and CycloneDX validators ever read. SPDX 3.0 is normalized to 2.x packages (licenses followed through relationships, custom ids expanded, each package's `spdxId` kept as `SPDXID`) and has its own structural validator. The original travels alongside as `Original`, because `--sbom-enriched` writes back in the serialization that came in: tag:value and XML are patched as text (a package's `PackageLicenseConcluded` line, a component's `<licenses>` placed where the schema's sequence puts it), so every byte feluda did not resolve stays put; 3.0 gains a `CreationInfo` of feluda's own, expression elements and `hasConcludedLicense` relationships, or has an explicit "no assertion" conclusion repointed. A new serialization is a reader into one of the two shapes plus a write-back, never a third shape.
- **SBOM license fields only state what the spec accepts.** `config/spdx_license_ids.txt` is the SPDX license list (the enum in CycloneDX's `spdx.schema.json`, embedded at build time); `spdx::listed_id` and `spdx::rewrite_expression` answer from it in the list's spelling. CycloneDX validates `license.id` against that list case sensitively, so `convert_spdx_license_to_cyclonedx` writes a listed id as `id`, a compound expression over listed licenses as `expression`, and anything else (a title `normalize_findings` could not name, an id newer than the list) as `name`. SPDX accepts listed ids, expressions over them and `LicenseRef-` ids the document defines, so `sbom::spdx::spdx_license_field` turns an unlisted license into a `LicenseRef-feluda-*` defined once in `hasExtractedLicensingInfos` through `LicenseRefs` (inside an expression only the unlisted id is replaced, so `Custom-1.0 OR MIT` stays a choice; texts that fold to one id get a hash suffix). The SPDX writer applies it in `prepare_spdx_document`, on the written copy only, so CycloneDX, converted from the model, still sees the stated text. `feluda sbom`, `--sbom-enriched` and `sbom validate` all go through these functions; don't reintroduce a character set check in their place. Refresh the list with `just update-spdx-ids`, never by hand. Upstream of all this, `SpdxPackage::with_license` keeps a license `convert_to_spdx_license_expression` refuses as long as `stated_license_title` calls it plain text (ASCII letters, digits, spaces, `.,:;()[]/'+-_&`), so a title with commas that no SPDX id names reaches the writers instead of becoming `NOASSERTION`; quotes, backslashes, control characters, `$ { } < >` and backticks still do. Keep `convert_to_spdx_license_expression` strict: it decides what is an expression, not what is a license.
- **Registry lookups have one home each.** `languages::resolve_license_for(ecosystem, name, version)` dispatches to the lookup its analyzer already uses. Add a new registry client to the language module, not to the dispatcher.
- **Every outgoing request goes through `src/http_stats.rs`.** Use `http_stats::get(url)` where you would write `reqwest::blocking::get`: a bare `get` sends no User-Agent, and Maven Central's search API answers that with a 403. A client of its own starts from `http_stats::client_builder()` (or `async_client_builder()`), which sets the User-Agent and the `[timeouts]` connect and request limits (7 s and 30 s by default, `FELUDA_TIMEOUTS_*`); a client that needs a shorter total sets `.timeout(...)` on top, as pkg.go.dev, NuGet, crates.io and ClearlyDefined do with 10 s. Its requests are wrapped in `http_stats::send(url, || ...)` (or `send_async`). `send` counts transport errors per host and port (a builder error is not counted, any response resets the count); after `GIVE_UP_AFTER` (3) in a row it prints one stderr line and returns `FeludaError::HostSkipped` for every later request to that host without sending it. Giving up is final for the run, even if a request already in flight answers later. `send` is also the one retry policy: a 429 or 503 is asked again up to `ATTEMPTS` (4) times in all, pausing for `Retry-After` (seconds or an HTTP date) or else a jittered backoff of 1 s doubling to an 8 s cap, and never more than `RETRY_BUDGET` (30 s) in total per request; a `Retry-After` past the budget is not waited out, and the last response goes back to the caller as it came, so `http_stats::is_busy(status)` tells a caller its retries are spent (Go then skips its fallback to latest, ClearlyDefined its second attempt). The first time a host is still busy after its retries, one stderr line says so. Don't add a retry loop for these statuses in a language module. `send` and `send_async` take a closure that builds the request, since it may be called more than once. With `FELUDA_REQUEST_STATS=<path>` set, `main` writes a per host tally (requests, statuses, transport errors, skipped, retries and time spent pausing for them, time to headers) to that path as JSON when the run ends. This is how request counts are measured and how a dead registry stops costing a timeout per dependency, so a new request that bypasses it makes the counts wrong and waits on a host the run has already given up on.
- **Every external command goes through `src/command.rs`.** Use `command::list(label, cmd)` or `command::lookup(label, cmd)` where you would write `cmd.output()`. `list` is for a command that produces the dependency list (`cargo metadata`, which `parser::cargo_metadata` runs through `MetadataCommand::cargo_command()`, `go mod graph`, `dotnet list package`, `uv`, the npm/pnpm/yarn list commands, `bazel query`) and gets `[timeouts] command` (300 s); `lookup` is for a per package or one-off command (`npm view`, `pnpm why`, `pkg-config`, `dpkg-query`, `rpm`, `go env`, `Rscript`, `gem env`, `python -c site`) and gets `[timeouts] request` (30 s), since it stands in for a registry request. A command past its deadline is killed (the direct child only, so Ctrl-C still reaches every process, and a grandchild holding the pipes is not waited for) and returns `io::ErrorKind::TimedOut` with its output discarded, so the call site takes the fallback it already has for a command that fails; never feed partial output to a parser. The label names the command, not the package (`"npm view"`, not the spec), because it is both what the stderr line says and what timeouts are counted against: a `list` label is not run again after one timeout (one stderr line), a `lookup` label after `GIVE_UP_AFTER` (3) in a row. A command that bypasses the module can hang the scan. `command::interactive(cmd)` is the third kind, for a command the user watches and may answer (`sudo dpkg -i`, a `cargo install` compiling for minutes): it inherits the terminal and has no deadline, so nothing a scan runs should use it.
- **Feluda updates itself through whatever installed it.** `src/self_update.rs` reads the binary's path first (`/Cellar/feluda/`, `.cargo/bin`, `$CARGO_HOME/bin`, `/usr/pkg`), then asks `pacman`, `dpkg-query` and `rpm` whether they own it. Anything else is `Unknown`, which is left alone and exits 1, since running `cargo install` over a copy in `/usr/local/bin` would leave two installs. `update` stays on the installed major version and `upgrade` takes the newest release, minor or major. cargo and `.deb`/`.rpm` installs take an exact version; Homebrew, the AUR and pkgsrc install only what they offer, so `decide` returns `NeedsUpgrade` rather than let `update` cross a major version. Versions come from the crates.io sparse index, which has no rate limit. Only `.deb`/`.rpm` installs ask the GitHub releases API, because they need its package files; don't move the others back to it, since 60 requests an hour per IP runs out on a shared address. A `.deb`/`.rpm` install downloads `feluda-<tag>-<arch>.<ext>`, the name `release-binaries.yml` gives its assets, and skips a release without one, so renaming those assets breaks this. Install commands run from a temp dir, which holds the download and keeps a project's `rust-toolchain.toml` out of `cargo install`. The outcome is read back from `feluda --version` on `PATH`, never the running path, because `brew upgrade` removes the old Cellar; a package manager that lags is reported as still on the old version, not claimed as updated. That read depends on the `Feluda v` line in `print_version_info`. `FELUDA_UPDATE_INDEX` and `FELUDA_UPDATE_RELEASES` are read straight from the environment and must stay out of `FeludaConfig`: `.feluda.toml` comes from the current directory, and a cloned project must not choose what gets installed with `sudo`. The GitHub token only goes to the default URL for the same reason.
- **A Python project resolves through uv first.** `resolve_with_uv` runs `uv lock --dry-run` (then reads `uv.lock`) or `uv pip compile <file>` from the project directory, so the report is what uv would install. Only when uv is missing or fails does Feluda crawl PyPI itself, to a fixed depth: it skips `requires_dist` entries behind `extra ==` (nothing asks for a transitive package's extras), asks for an exact version only when it has one, and fetches each `name@version` once per run (`PYPI_JSON`). A package's license is PEP 639's `license_expression`, then `info.license` when it is a name rather than a pasted text, then a `License ::` classifier. With and without uv the same project can report a different set, so say which one a result came from.
- **ClearlyDefined is the exception, and deliberately not a language module.** It answers for every ecosystem at once, so it lives in `src/clearlydefined.rs` and runs as a pass over finished findings rather than inside an analyzer: `resolve_unknown_licenses(&mut findings, strict)` picks out what is still unresolved, maps it onto a ClearlyDefined coordinate, asks in one batch, and reclassifies what it fills in. Each scan source calls it once where its findings are final — the SBOM ingest before it writes the enriched copy, `scan_filesystem` after `classify_findings`, and `analyze_dependencies` at the end of the manifest branch. It returns the indices it changed, which is how the enriched SBOM knows what to write back. Only `licensed.declared` is read; the per-file scan results in the same document describe fixtures and vendored code inside the package. `[clearlydefined] definitions` swaps the service for a JSON file of definitions (the API's own shape, or bare license strings) for air gapped builds; when set, neither the endpoint nor the answer cache is touched. `--update-definitions` writes that file: the file answers first, the service answers the rest, and afterwards every finding with a coordinate is merged back in (registry answers too, since an air gapped run loses the registries as well), with service misses recorded as `NOASSERTION` placeholders. An entry that already names a license is never overwritten, and a file that exists but does not parse is left alone.
- **A pnpm project is its lockfile.** `read_pnpm_lockfile` reads `pnpm-lock.yaml` with `serde_yaml` and takes the keys of `packages` (lockfile 5.x `/name/version`, 6.0 `/name@version(peers)`, 9.0 `name@version`), preferring an entry's own `name`/`version` for packages from outside the registry. When it parses, it is the whole answer: `pnpm list` and the `node_modules` scans only run when it does not, since they count orphans from earlier installs (#98). Node dependencies are `(name, version)` pairs, so two installed versions are two rows, and `get_license_from_pnpm_metadata` answers from that exact version's store directory (scope `/` spelled `+`) before the version blind hoisted lookup. The rows come from `packages` and nothing else, but which workspace member declares a row (`sub_project`) comes from `importers`: `build_pnpm_workspace_attribution` maps each importer path to its member's `package.json` name (directory name if unnamed), since pnpm keeps its workspace in `pnpm-workspace.yaml` rather than `package.json`. A single importer is not a workspace, and when the lockfile gives no attribution (one importer, none, or it does not parse) the npm `workspaces` attribution is the fallback. Only direct dependencies get a member, as with npm.
- **A Conan recipe is read as text, never run.** `conanfile.py` is Python code from someone else, so `cpp.rs` parses it as text. `fetch_conan_recipe_at` asks the Conan v2 API for the latest recipe revision and then its `conanfile.py`, once per package and version in a run, and both the license and the transitive dependencies come from that one file. Several licenses are joined with `AND`. A `self.requires(...)` is skipped only when the `if` around it is certainly false under the recipe's `default_options`; a condition that can't be worked out (`self.settings.os`) keeps the dependency. Without that check `libcurl` reported 25 packages instead of 3, GPL ones included. In `f"oatpp/{self.version}"` and `"magnum/{}".format(self.version)` the version is the recipe's own; any other computed version is reported as `Unknown` and never looked up. A project's own `conanfile.py` goes through the same parser (`collect_conan_requires`), but there no branch is skipped. `feluda watch` clears the endpoint and the failed lookups before each pass (`reset_conan_caches`). Not handled yet: version ranges stay `Unknown` (#360), and options set in the project's own conanfile are ignored (#362).
- **Caching.** Three files in the user cache directory (`~/Library/Caches/feluda`, `$XDG_CACHE_HOME/feluda`, `%LOCALAPPDATA%\feluda`): `github_licenses.json` for the GitHub license table (30 days), `osi_licenses.json` for the OSI approval table (30 days) and `clearlydefined.json` for ClearlyDefined answers (7 days, misses cached too). All go through the generic cache helpers in `src/cache.rs`; `feluda cache` reports all three and `--clear` removes all three. A failed OSI refresh uses a stale cache when available, otherwise the built-in approval list, emits one warning because other licenses may read `Unknown`, and writes a `retry_after` six hours out into the entry so a host that never answers costs one timeout per window, not one per run. `timestamp` is left alone (0 for the built-in list, meaning never fetched), so `feluda cache` still reports the table as stale with its real age. Every entry `opensource.org/api/licenses` returns is an approved license; its per entry `approved` flag is only true for licenses approved since 2025, so `osi_approved_from_api` does not read it.
- **Configuration layering.** `figment` merges defaults → `.feluda.toml` → environment variables. See `src/config.rs`. The environment layer splits keys on `_`, so a new field has to be one word (`concurrency`, `definitions`, `[timeouts] connect`) to be reachable as `FELUDA_<SECTION>_<FIELD>`; `max_depth` is not reachable from the environment for this reason.
- **Error handling.** `thiserror`-based `FeludaError` in `src/debug.rs` with `FeludaResult<T>` alias. Debug mode (`--debug`) enables verbose logging.
- **An empty list is not proof of an empty project.** Analyzers return a plain `Vec<LicenseInfo>`, so a dependency file that can't be read is reported through `src/unreadable.rs`. `parser.rs` calls `unreadable::check(&path)` on the manifest before its analyzer runs, except for `requirements.txt`. After uv runs, `python.rs` checks that file and its local `-r` / `--requirement` includes, trusting a successful `uv pip compile` for expanded paths, remote includes and non-UTF-8 input. Without a successful compile, record unresolved includes and decoding errors, keeping readable requirements in the report. Analyzers check the lockfiles and workspace members they read themselves, and `unreadable::record(&path, reason)` also covers a required tool that failed with no fallback left. A missing optional file is not a failure, and neither is a tool that failed while a fallback worked. `parse_root` prints one stderr line per file, `--fail-on-restrictive` and `--fail-on-incompatible` then exit 1, and `feluda sbom` and `feluda generate` write nothing (#326, #333).

---

## Documentation Structure

```
docs/
├── source/              # Sphinx RST source files
│   ├── conf.py          # Sphinx configuration
│   ├── index.rst        # Documentation root
│   └── ...              # RST pages
├── requirements.txt     # Python dependencies (Sphinx, etc.)
└── build/               # Generated output (gitignored)
```

Documentation is hosted on ReadTheDocs. When updating docs, place content in `docs/source/` and follow RST formatting.

`docs/source/performance.rst` and its charts in `docs/source/_static/benchmarks/` are generated by `bench/harness/docs_page.py` from `bench/results/`. Each chart comes in a light and a `_dark` variant, shown through Shibuya's `light-only` / `dark-only` classes. Change the page's prose in `bench/report/performance.rst.tmpl` and regenerate; an edit to `performance.rst` itself is lost on the next run. `bench/README.md` covers the harness.

---

## Tech Stack & Tooling

| Tool | Purpose | Notes |
|------|---------|-------|
| **Rust** | Core CLI | Edition 2021, MSRV 1.88 |
| **Cargo** | Build system | `cargo build --release` |
| **Just** | Task runner | `justfile` — run `just` for available commands |
| **clap** | CLI parsing | Derive-based, see `src/cli.rs` |
| **thiserror** | Error types | `FeludaError` in `src/debug.rs` |
| **figment** | Configuration | Layered config: TOML + env vars |
| **reqwest** | HTTP client | For GitHub API calls (blocking mode) |
| **rayon** | Parallelism | Parallel dependency analysis |
| **tar** / **flate2** / **ruzstd** | Image archives | `--image-archive`: tar container and layers, gzip and zstd. All pure Rust, no C toolchain |
| **ratatui** | TUI framework | Interactive terminal UI (`--gui`) |
| **serde** / **serde_json** / **serde_yaml** | Serialization | JSON/YAML output, config parsing |
| **cargo_metadata** | Rust analysis | Cargo dependency resolution |
| **quick-xml** | Java analysis, CycloneDX XML | Pull reader for `pom.xml` and CycloneDX XML BOMs. 0.42+ content is `&str` and non UTF-8 input is an error |
| **notify** | Watch mode | Filesystem events for `feluda watch` |
| **Sphinx** | Documentation | RST-based, deployed to ReadTheDocs |
| **clippy** | Linting | Enforced: `-D warnings` (zero warnings policy) |
| **cargo fmt** | Formatting | Standard rustfmt |

---

## Build & Development

### Quick Commands

```sh
just build          # Format → lint → test → release build
just test           # Run all Rust tests
just format         # Format Rust code
just lint           # Clean → fmt check → clippy
just test-ci        # Full CI check (format → clippy → test)
just clean          # Remove build artifacts
just setup          # Configure git hooks
just update-spdx-ids  # Refresh config/spdx_license_ids.txt from CycloneDX's schema
just update-spdx-names  # Refresh config/spdx_license_names.txt from spdx/license-list-data
just install        # Build + install to /usr/local/bin
just bench-page     # Rebuild the Performance docs page from bench/results (no network)
just bench          # Run the whole benchmark study (hours; needs BENCH_WORK, see bench/README.md)
```

### Building from Source

```sh
# Full build
cargo build --release

# Run tests
cargo test

# Run specific test
cargo test test_name

# Run with debug output
cargo run -- --debug --path ./examples/rust-example
```

### Documentation

```sh
just docs-setup     # Install Sphinx + dependencies (one-time)
just docs-build     # Build HTML documentation
just docs-serve     # Local dev server with live reload
just docs-check     # Lint RST + strict build + link check
```

### Testing with Example Projects

```sh
just test-examples  # Run feluda against all example projects

# Or manually:
cargo run -- --path examples/rust-example
cargo run -- --path examples/node-example
cargo run -- --path examples/go-example
cargo run -- --path examples/python-example
```

---

## Testing

- **Unit tests** live alongside source code (standard Rust `#[cfg(test)]` modules).
- **Integration tests** in `tests/` drive the real binary (`CARGO_BIN_EXE_feluda`) against fixtures built in temp directories. They must pass offline: fixtures are crafted so licenses resolve locally, and every harness sets `FELUDA_CLEARLYDEFINED_ENABLED=false` so the suite never depends on a third party service. Keep that env var on any new harness that runs the binary.
- **Testing something that talks to the network** — point it at a stub server rather than the real one. `tests/clearlydefined_integration.rs`, `tests/conan_center_integration.rs` and `tests/osi_cache_integration.rs` run a `TcpListener` on localhost and point the binary at it (`FELUDA_CLEARLYDEFINED_ENDPOINT`, `FELUDA_CONAN_ENDPOINT`, or `[osi] endpoint` in a `.feluda.toml` in the run's working directory); they also give each run its own user/cache directories, since a cached answer would otherwise mean the stub is never called. Live checks against a real service go behind `#[ignore]`.
- **SBOM format fixtures resolve through a definitions file.** `tests/sbom_formats_integration.rs` drives tag:value, CycloneDX XML and SPDX 3.0 through ingest, `--sbom-enriched`, `sbom validate` and generation. Licenses feluda has to resolve come from a `FELUDA_CLEARLYDEFINED_DEFINITIONS` file, with fixture crates that no registry knows, so enriched copies are exercised offline.
- **Image fixtures are built at test time.** `tests/image_archive_integration.rs` writes the same two layers out as an OCI layout directory, an OCI archive, a legacy `docker save` tarball and a gzipped one with the `tar` and `flate2` crates, and asserts all four report identically. Nothing binary is checked in for it.
- **Self update tests never touch a real package manager.** `tests/self_update_integration.rs` copies the real binary to the path an install method uses (detection reads that path), puts fake tools alone on `PATH` that log their arguments, and answers from a stub through `FELUDA_UPDATE_INDEX` and `FELUDA_UPDATE_RELEASES`. Versions are derived from `CARGO_PKG_VERSION`, so a release bump doesn't break them.
- **Dev dependencies** include `tempfile`, `mockall`, `http`, `temp-env`, `serial_test`.
- Always run `cargo test` before committing.
- The CI expects zero clippy warnings: `cargo clippy --all-targets --all-features -- -D warnings`.

---

## Code Conventions

### Rust

- Follow standard Rust naming: `snake_case` for functions/variables, `PascalCase` for types.
- Use `thiserror` for error types. Add new variants to `FeludaError` in `src/debug.rs`.
- Keep `#[allow(dead_code)]` annotated with a `// TODO:` comment or trait explanation.
- Use `log()` / `log_debug()` / `log_error()` from `src/debug.rs` for debug output (only prints when `--debug` is active).
- The `LoadingIndicator` / `with_spinner()` in `src/cli.rs` provides user-facing progress. Use it for long operations.
- Language parsers should implement the analysis pattern: detect → parse manifest → resolve licenses (local then network).

### Commit Messages

Follow conventional commits:

```
feat: description          # New feature
fix: description           # Bug fix
chore: description         # Maintenance, deps, CI
docs: description          # Documentation only
refactor: description      # Code restructuring
test: description          # Adding/fixing tests
```

### Branching

- `main` — stable release branch
- `feat/*` — feature branches
- `fix/*` — bug fix branches
- `chore/*` — maintenance branches
- `docs/*` — documentation branches

---

## Versioning

- Version source of truth: `Cargo.toml` (`version = "X.Y.Z"`). `Cargo.lock` picks it up on the next build.
- A version bump must also update `release = 'vX.Y.Z'` in `docs/source/conf.py`. It drives the version pill in the docs sidebar, and `just publish` does not touch it. Run `just sync-version` after editing `Cargo.toml` to copy the version across.
- Follow [Semantic Versioning](https://semver.org/).
- `just publish` handles: build → test → package → crates.io publish → git tag → push tag.
- Full release steps: `docs/source/contributing/releasing.rst`.

---

## CLI Commands Reference

```sh
# Default: License analysis
feluda                                    # Analyze current directory
feluda --path /path/to/project            # Analyze specific path
feluda --language rust                    # Force language detection
feluda --repo https://github.com/user/repo  # Analyze remote repo
feluda --sbom-input sbom.json             # Analyze an existing SPDX (JSON, tag:value, 3.0) or CycloneDX (JSON, XML) document
syft nginx:latest -o spdx-json | feluda --sbom-input -   # ...or one piped in
feluda --sbom-input sbom.json --sbom-enriched out.json   # Re-emit it with resolved licenses
feluda --filesystem ./rootfs              # Catalog installed OS packages + language artifacts
feluda sbom spdx --filesystem ./rootfs    # ...and describe them in an SBOM
feluda --image-archive app.tar            # Same, from a docker save tarball or OCI layout
feluda --image-archive app.tar --platform linux/arm64   # ...picking one image out of a multi platform archive
feluda sbom spdx --image-archive app.tar  # ...and describe it in an SBOM

# Output formats
feluda --json                             # JSON output
feluda --yaml                             # YAML output
feluda --gist                             # Concise summary
feluda --verbose                          # Detailed with OSI status
feluda --gui                              # Interactive TUI mode

# Filtering
feluda --restrictive                      # Show only restrictive licenses
feluda --incompatible                     # Show only incompatible licenses
feluda --osi approved                     # Filter by OSI status
feluda --project-license MIT              # Check compatibility against MIT

# CI/CD
feluda --fail-on-restrictive              # Exit 1 if restrictive found
feluda --fail-on-incompatible             # Exit 1 if incompatible found
feluda --ci-format github                 # GitHub Actions output
feluda --ci-format jenkins                # JUnit XML output
feluda --output-file report.txt           # Write to file

# Subcommands
feluda generate                           # Generate NOTICE / THIRD_PARTY_LICENSES
feluda sbom                               # Generate all SBOM formats
feluda sbom spdx --output sbom.json       # Generate SPDX SBOM
feluda sbom cyclonedx --output sbom.json  # Generate CycloneDX SBOM
feluda sbom cyclonedx --spec-version 1.4  # ...in an older spec version (spdx: 2.2 | 2.3 | 3.0)
feluda sbom spdx --format tag-value       # SPDX 2.x as tag:value (--spdx-format on `feluda sbom`)
feluda sbom cyclonedx --format xml        # CycloneDX as XML (--cyclonedx-format on `feluda sbom`)
feluda sbom --spdx-version 2.2 --cyclonedx-version 1.5   # Both formats, each pinned
feluda sbom validate sbom.json            # Validate SBOM file (SPDX JSON, tag:value, 3.0; CycloneDX JSON, XML)
feluda cache                              # Show cache status
feluda cache --clear                      # Clear cache
feluda init                               # Write .feluda.toml and .pre-commit-config.yaml
feluda watch                              # Re-scan whenever a dependency file changes
feluda update                             # Newest minor or patch release of the installed major version
feluda upgrade                            # Newest release, including a new major version
feluda update --check                     # Show what would be installed and how, changing nothing
feluda --restrictive --json watch         # Scan flags go before the subcommand

# Options
feluda --github-token <token>             # Authenticated API requests
feluda --no-local                         # Skip local license detection
feluda --no-vendor-scan                   # Skip the vendored/unmanaged tree walk
feluda --no-clearlydefined                # Skip the ClearlyDefined lookup for unresolved licenses
feluda --update-definitions               # Record resolved licenses into [clearlydefined] definitions
feluda --strict                           # Strict license parsing
feluda --debug                            # Enable debug logging
```

---

## Important Files to Know

| File | Why It Matters |
|------|----------------|
| `Cargo.toml` | Version, dependencies, metadata — start here |
| `src/cli.rs` | All CLI arguments and subcommands (clap derive) |
| `src/main.rs` | Command dispatch, `CheckConfig`, `run()` |
| `src/debug.rs` | `FeludaError` enum, `FeludaResult`, debug logging |
| `src/config.rs` | Configuration loading (figment: defaults → TOML → env) |
| `src/parser.rs` | Project discovery, language detection, parse coordination |
| `src/licenses.rs` | License analysis, compatibility checking, GitHub API, `normalize_findings` |
| `src/spdx.rs` | SPDX expressions, the listed ids, and `stated_to_expression` for registry wording |
| `src/languages/mod.rs` | `Language` enum, `LanguageParser` trait, file patterns |
| `src/languages/*.rs` | Per-language dependency parsers |
| `src/reporter.rs` | Output formatting (text, JSON, YAML, CI, gist) |
| `src/table.rs` | TUI interface (ratatui) |
| `src/sbom/mod.rs` | SBOM generation entry point, `SpdxVersion` / `CycloneDxVersion` / `SpecVersions` |
| `src/sbom/ingest.rs` | SBOM ingest (`--sbom-input`), the non-manifest scan source |
| `src/filesystem/mod.rs` | Filesystem scan (`--filesystem`), the installed-tree scan source |
| `src/image/mod.rs` | Image archive scan (`--image-archive`), squashes layers then reuses the filesystem scan |
| `src/purl.rs` | `Ecosystem` enum, PURL building and parsing |
| `src/clearlydefined.rs` | ClearlyDefined fallback for licenses nothing else resolved |
| `src/cache.rs` | GitHub/OSI license tables and ClearlyDefined answer caching |
| `src/self_update.rs` | `feluda update` and `feluda upgrade`: install detection, version policy, running the install |
| `config/license_compatibility.toml` | License compatibility matrix |
| `config/spdx_license_ids.txt` | SPDX license and exception ids, the list CycloneDX accepts as `license.id` |
| `config/spdx_license_names.txt` | SPDX license titles, which registry wording is matched against |
| `action.yml` | GitHub Action definition |
| `justfile` | All development task commands |
| `.feluda.toml` | User configuration (restrictive overrides, ignores, custom licenses, lookup concurrency, network and command timeouts, ClearlyDefined toggle, SBOM spec versions) |
| `skills/feluda/SKILL.md` | Claude Code skill — install in any project to get auto license checks |
| `bench/README.md` | Benchmark harness: setup, running cells, regenerating the Performance page |

---

## Common Tasks for Agents

### Adding a new language

1. Create `src/languages/<lang>.rs` with an `analyze_<lang>_licenses()` function.
2. Add the `Language` variant to the `Language` enum in `src/languages/mod.rs`.
3. Add file pattern matching in `Language::from_file_name()`.
4. Add file pattern constants if needed (e.g., `LANG_PATHS`).
5. Wire up the parser in `src/parser.rs` (import + match arm in the scanning logic, with `unreadable::check` on the manifest).
6. Export the module in `src/languages/mod.rs`.
7. Add a test example project in `examples/<lang>-example/`.
8. Update `just test-examples` in `justfile`.
9. Add tests.
10. Update docs and README.

### Adding a new CLI flag

1. Add the field to the `Cli` struct in `src/cli.rs`.
2. Wire it through `CheckConfig` in `src/main.rs` if it affects analysis.
3. Handle it in the appropriate command handler.
4. Add tests.
5. Update README usage section.

### Adding a new subcommand

1. Add the variant to `Commands` enum in `src/cli.rs`.
2. Create handler function (in existing module or new module).
3. Add match arm in `run()` in `src/main.rs`.
4. Add tests.
5. Update README and docs.

### Adding a new error type

1. Add a variant to `FeludaError` in `src/debug.rs`.
2. Use `thiserror` `#[error("...")]` for the display message.
3. Add `#[from]` if it wraps a standard error type.

### Adding a new output format

1. Add the format logic in `src/reporter.rs` (or a new module).
2. Add CLI flag in `src/cli.rs`.
3. Wire through `ReportConfig` in `src/reporter.rs`.
4. Add tests.

### Modifying the license compatibility matrix

1. Edit `config/license_compatibility.toml`.
2. Test with `cargo run -- --project-license <LICENSE> --path examples/rust-example`.
3. **Consult legal expertise** — compatibility rules have legal implications.

---

## Gotchas & Pitfalls

- **`*.json` is gitignored.** The `.gitignore` includes `*.json`, so JSON files in the repo root won't be tracked. Config JSON files should use TOML instead.
- **clippy must pass with zero warnings** — CI enforces `-D warnings`.
- **License expressions in SBOMs have no length limit.** Neither SPDX nor CycloneDX sets one, and a long expression is usually a package bundling many licensed components. The old 100 and 200 character caps replaced real expressions with `NOASSERTION` (#257); don't add a length check back to `convert_to_spdx_license_expression` or the package validation in `src/sbom/spdx.rs`.
- **SPDX timestamps are whole seconds.** SPDX 2.x requires `YYYY-MM-DDThh:mm:ssZ`, and the reference SPDX tools reject chrono's default fractional seconds outright. `DateTime` fields in `src/sbom/spdx.rs` go through `#[serde(with = "spdx_timestamp")]`; a new one has to as well. Check SPDX output with `pyspdxtools -i` (from `pip install spdx-tools`), which also catches undefined `LicenseRef-` ids that a JSON schema cannot.
- **Top level errors print only under `--debug`.** `FeludaError::log` goes through the debug logger, so an error returned from `run()` exits 1 silently. Validation that a user needs to see prints its own `❌` line on stderr before returning (see `input_error` in `src/sbom/ingest.rs`, `usage_error` in `src/clearlydefined.rs`).
- **A C or C++ project reports only what its build declares.** Host tools (`pkg-config`, dpkg, `/usr/share/doc`) may answer questions about a package the build names, such as its license or its `Requires`, but never supply the list itself: the old `pkg-config --list-all` fallback for a Makefile that declares nothing reported the scanning machine's libraries as the project's dependencies. A `-l` linker flag counts only at the start of a word, so `golangci-lint`, `--locale` and `--lastname` are not libraries.
- **`dotnet list package` repeats packages.** At a solution root it lists each package once per project and once per target framework (RestSharp: 4,768 lines for 351 packages). `parse_dotnet_list_output` keeps each name and version once; keep it that way, or every repeat is looked up again.
- **`npm view <name>@<range> license --json` can answer with an array**, one entry per matching version, oldest first. `license_from_npm_view_output` takes the last (newest) entry and also reads an object's `type`; JSON text is never a license.
- **The `--debug` flag controls logging.** All `log()`, `log_debug()`, `log_error()` calls in `src/debug.rs` are no-ops unless `--debug` is active.
- **`reqwest` is in blocking mode.** Despite `tokio` being a dependency, HTTP calls use `reqwest::blocking`. This is intentional for CLI simplicity.
- **The ClearlyDefined API needs HTTP/1.1.** It accepts an HTTP/2 POST and never answers it, so its client sets `http1_only()`. It also intermittently hangs on HTTP/1.1 (accepts the request, never responds), which is why that client has a short timeout, one retry on a fresh connection, and gives up on the run after a batch fails twice (before the shared three-in-a-row give-up in `http_stats` would). Don't remove either without testing against the live service.
- **After a release, `target/debug/feluda` can go stale.** `cargo package` (run by `just publish`) verifies the crate from `target/package/feluda-X.Y.Z/` in the same target directory, and the debug bin's dep-info can end up pointing at that copy. Cargo then calls the bin fresh whatever changes in `src/`, and integration tests (`CARGO_BIN_EXE_feluda`) run the old binary. If tests fail for code you did not touch, or a change has no effect, `cargo clean` (which `just lint` does) fixes it.
- **`serial_test` is used for tests that share global state.** Some tests modify static state (e.g., debug mode, GitHub token). Use `#[serial]` for these.
- **The `progress` module and `LoadingIndicator`** write directly to stdout with ANSI escape codes. They're skipped in debug mode to avoid garbled output.
- **Configuration validation is strict.** Duplicate licenses in restrictive/ignore lists, empty license strings, and licenses appearing in both lists are caught. See `src/config.rs`.
- **GitHub Action (`action.yml`)** uses the published crate, not a source build. Keep it in sync with CLI changes.
- **`plan/` is gitignored.** Local planning only — never commit anything in it.
- **The benchmark corpus is untrusted code.** `bench/` clones the public repositories pinned in `bench/corpus/repos.toml`; the harness never runs their scripts, build wrappers or tests (rules in `bench/README.md`), and a change to it must keep it that way. The synthetic ladder is committed as `bench/corpus/synthetic.tar.gz`, not as files, so its lockfiles stay out of GitHub's dependency graph; unpack it into `$BENCH_WORK`, never into the repository.

---

## CI Workflows

| Workflow | Trigger | What it does |
|----------|---------|-------------|
| `ci.yml` | Push to main, PRs | Format check + clippy + tests |
| `release-binaries.yml` | Release created | Builds binaries for Linux/macOS/Windows, creates DEB/RPM packages |

---

## Examples

The `examples/` directory contains test projects for each supported language:

- `rust-example/` — Rust project with `Cargo.toml`
- `node-example/` — Node.js project with `package.json`
- `go-example/` — Go project with `go.mod`
- `python-example/` — Python project with `requirements.txt`
- `c-example/` — C project
- `cpp-example/` — C++ project
- `r-example/` — R project
- `dotnet-example/` — .NET project
- `java-example/` — Java project
- `ruby-example/` — Ruby project
- `julia-example/` — Julia project with `Project.toml` and `Manifest.toml`
- `ci/` — CI integration examples (GitHub Actions, Jenkins)

Use these for testing. Run `just test-examples` to validate against all of them.
