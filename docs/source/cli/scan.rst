:description: Feluda scan command for detecting licenses in dependencies.

.. _cli-scan:

scan
====

.. rst-class:: lead

   The primary command for scanning dependencies and detecting licenses.

----

Basic Scan
----------

Feluda defaults to scanning the working directory, which is perfect for quick health checks before pushing code.

.. code-block:: bash

   feluda

Feluda prints a table describing each dependency's license, OSI status, restrictive flag, and compatibility hints.

----

Scan a Specific Path
--------------------

Point Feluda at another workspace without changing directories when you're triaging multiple repositories.

.. code-block:: bash

   feluda --path /path/to/project

Feluda walks the supplied directory recursively and reports results just like the default scan.

**Options:**

.. list-table::
   :header-rows: 1
   :widths: 25 75

   * - Flag
     - Description
   * - ``--path <PATH>``
     - Absolute or relative path to scan

----

Scan a Remote Repository
------------------------

Feluda can clone and inspect remote codebases, which keeps auditors away from messy temporary checkouts.

.. code-block:: bash

   feluda --repo <repository_url>

Feluda clones the repository into a temporary location, performs the scan, and removes the clone after inspection.

**Options:**

.. list-table::
   :header-rows: 1
   :widths: 25 75

   * - Flag
     - Description
   * - ``--repo <URL>``
     - Git repository URL (SSH or HTTPS)
   * - ``--ssh-key <PATH>``
     - Path to SSH private key for authentication
   * - ``--ssh-passphrase <PASS>``
     - Passphrase for the SSH key
   * - ``--token <TOKEN>``
     - HTTPS token for private repositories

**Example with SSH:**

.. code-block:: bash

   feluda --repo git@github.com:org/repo.git --ssh-key ~/.ssh/id_ed25519 --ssh-passphrase "passphrase"

**Example with HTTPS:**

.. code-block:: bash

   feluda --repo https://github.com/org/repo.git --token "ghp_xxxx"

.. note::
   Provide only the secrets you truly need; Feluda happily works with HTTPS tokens, SSH keys, or neither for public repos.

----

Scan an Existing SBOM
---------------------

Feluda can take an SBOM another tool produced in place of a project tree, which is how you check a
container image or a vendor-supplied inventory rather than a source checkout.

.. code-block:: bash

   syft nginx:latest -o spdx-json | feluda --sbom-input - --fail-on-restrictive

Feluda reads the SPDX or CycloneDX document, resolves the licenses it left unstated, and applies
every filter, output format and exit code exactly as it would to a source scan.

**Options:**

.. list-table::
   :header-rows: 1
   :widths: 25 75

   * - Flag
     - Description
   * - ``--sbom-input <FILE>``
     - SPDX (JSON, tag\:value, 3.0) or CycloneDX (JSON, XML) document to analyse, or ``-`` for stdin
   * - ``--sbom-enriched <FILE>``
     - Write the input document back out with the licenses Feluda resolved

See :ref:`sbom-ingest` for the full behaviour.

----

Scan a Filesystem
-----------------

Feluda can catalogue a filesystem itself, reading the databases the system's own package managers
keep. This is how you check a shipped artifact without another cataloguing tool in the loop.

.. code-block:: bash

   docker export app | tar -x -C rootfs
   feluda --filesystem rootfs --fail-on-restrictive

Alpine (apk), Debian or Ubuntu (dpkg) and the RPM distributions (Fedora, RHEL and derivatives) are
covered. The same path works on an extracted image layer, a chroot, a mounted disk, or any
installation tree.

**Options:**

.. list-table::
   :header-rows: 1
   :widths: 25 75

   * - Flag
     - Description
   * - ``--filesystem <PATH>``
     - Root filesystem or installation tree to catalogue installed OS packages from

See :ref:`cli-filesystem` for the full behaviour.

----

Scan an Image Archive
---------------------

An image does not have to be exported first. ``--image-archive`` takes a ``docker save`` tarball or
an OCI image layout, squashes the layers itself and catalogues the result the same way:

.. code-block:: bash

   docker save app:latest > app.tar
   feluda --image-archive app.tar --fail-on-restrictive

**Options:**

.. list-table::
   :header-rows: 1
   :widths: 25 75

   * - Flag
     - Description
   * - ``--image-archive <PATH>``
     - A ``docker save`` tarball, an OCI image layout directory, or either gzip or zstd compressed
   * - ``--platform <OS/ARCH>``
     - Which image to take out of a multi platform archive, as ``linux/arm64`` or ``linux/arm/v7``

See :ref:`cli-image-archive` for the full behaviour, and :ref:`cli-containers` for the routes from
an image reference to an archive.

----

Scan a Workspace or Monorepo
----------------------------

Feluda automatically detects multi-package projects and produces one unified
report covering every sub-project, so you don't have to run separate scans.

**Cargo workspaces** — point Feluda at the workspace root (the directory
containing the ``[workspace]`` ``Cargo.toml``). Workspace members themselves
are excluded from the report; their transitive dependencies are attributed to
the member that pulls them in.

**npm/yarn/pnpm workspaces** — point Feluda at the directory containing the
root ``package.json`` with the ``workspaces`` field. Each dependency is
attributed to the workspace package(s) that declare it.

**pnpm projects** are read from ``pnpm-lock.yaml`` alone (lockfile versions 5, 6 and 9), so the
report lists exactly what pnpm installed, the same set ``pnpm list --depth Infinity`` shows. Two
installed versions of one package are two rows, each with the license of its own version, and a
package left in ``node_modules`` by an earlier install is not reported. ``pnpm list`` and the
``node_modules`` scans are used only when the lockfile cannot be read. A lockfile with several YAML
documents (recent pnpm releases put the lockfile of the pinned pnpm first) is read from its last document.

**Go workspaces** — point Feluda at the directory containing ``go.work``.
Feluda parses the ``use`` directives, scans each member module, and merges
the results.
Modules listed under ``use`` are part of the project and are not reported
as dependencies, regardless of the version another member requires.

**Python uv workspaces** — point Feluda at the directory containing the root
``pyproject.toml`` with a ``[tool.uv.workspace]`` section. Feluda expands the
``members`` glob list (honoring ``exclude``), reads each member's
``pyproject.toml``, and attributes every declared dependency to its member.

.. code-block:: bash

   feluda --path /path/to/monorepo

In a monorepo scan, Feluda's standard table grows a *Workspace breakdown*
section listing the dependency count per sub-project:

.. code-block:: text

   📦 Total dependencies scanned: 142

   🧩 Workspace breakdown:
     • 98 api
     • 76 worker
     • 42 cli

In ``--verbose`` mode, the table also gains a **Sub-project** column showing
which workspace member(s) pulled in each dependency. Shared dependencies list
all owners separated by commas.

In ``--json`` and ``--yaml`` output, every dependency carries an optional
``sub_project`` field. The field is omitted entirely for non-workspace scans
to keep the schema stable.

----

Code That No Manifest Records
-----------------------------

Manifests only describe what a package manager installed. Code can enter a
repository other ways — pasted in by an AI assistant, copied from another
project, or vendored wholesale — and every one of those routes carries the
original license with it. The default scan looks for that code too, and the
findings appear as ordinary rows in the same report, so every filter, output
format, and exit code applies to them unchanged.

Findings are named by their path and marked in the version column:

.. list-table::
   :header-rows: 1
   :widths: 20 80

   * - Version marker
     - Meaning
   * - ``own source``
     - A source file in your own tree whose header declares a foreign license
       (``SPDX-License-Identifier:`` or a GNU grant banner)
   * - ``vendored``
     - A package directory inside ``vendor/``, ``third_party/``, ``external/``
       and similar directories
   * - ``unmanaged``
     - A directory elsewhere in the tree carrying a ``LICENSE``/``COPYING``
       file that no manifest accounts for

.. code-block:: text

   │ src/pasted.py       │ own source │ GPL-3.0-only │ true  │ Incompatible │
   │ vendor/gpl-lib      │ vendored   │ GPL-3.0      │ true  │ Incompatible │
   │ third_party/mystery │ vendored   │ No License   │ true  │ Unknown      │
   │ scripts/snippet     │ unmanaged  │ GPL-2.0      │ true  │ Incompatible │

A vendored directory carrying no license at all is still reported, because
code copied in with no attribution is exactly what these scans exist to
surface. It is also reported as **restrictive**, without needing ``--strict``.

That is deliberately stricter than how Feluda treats a dependency whose
license it could not resolve. An unresolved dependency license is a gap in
Feluda's knowledge, so it stays non-restrictive unless you ask for
``--strict``. A directory of code sitting in your tree with no license file
and no SPDX header is a different kind of claim: it is an observation about
the code itself, and no license means no grant of permission. So
``--fail-on-restrictive`` stops a build on unattributed vendored code by
default.

Feluda suppresses the obvious duplicates: a vendored directory matching a
dependency the manifests already declare (a ``go mod vendor`` tree, say) is
reported once, by the language analyzer, and a stray license file that merely
restates your own project license is not a finding.

The vendored/unmanaged pass walks the whole source tree, which costs time on
very large repositories. Skip it with:

.. code-block:: bash

   feluda --no-vendor-scan

**Options:**

.. list-table::
   :header-rows: 1
   :widths: 25 75

   * - Flag
     - Description
   * - ``--no-vendor-scan``
     - Skip the vendored/unmanaged dependency tree walk

----

Control Local vs Remote Detection
---------------------------------

Feluda defaults to examining local manifest files (``Cargo.toml``, ``node_modules``) before calling APIs; sometimes you want the opposite.

.. code-block:: bash

   feluda --no-local

Feluda skips filesystem lookups and goes straight to remote sources, which is slower but ensures up-to-date results.

**Options:**

.. list-table::
   :header-rows: 1
   :widths: 25 75

   * - Flag
     - Description
   * - ``--no-local``
     - Force remote-only detection from GitHub or registries

----

Resolve the Last Unknowns
-------------------------

Anything still unresolved after local files and registries goes to ClearlyDefined, whose curated
definitions often name a license Feluda could not find on its own. It runs on every scan source and
fails silently, so an unreachable service leaves the report exactly as it would have been.

.. code-block:: bash

   feluda --no-clearlydefined

**Options:**

.. list-table::
   :header-rows: 1
   :widths: 25 75

   * - Flag
     - Description
   * - ``--no-clearlydefined``
     - Skip the ClearlyDefined lookup for unresolved licenses
   * - ``--update-definitions``
     - Record what the scan resolved into the configured definitions file, for offline scans

See :ref:`cli-clearlydefined` for what is asked, what comes back, and how to point it elsewhere.

----

Authenticate with GitHub
------------------------

Large scans burn through unauthenticated rate limits quickly.

**Inline token:**

.. code-block:: bash

   feluda --github-token <your_token>

Feluda uses the supplied token for that invocation only.

**Environment variable:**

.. code-block:: bash

   export GITHUB_TOKEN=<your_token>

Feluda automatically picks up the variable, so every subsequent command benefits from 5,000 requests/hour.

.. important::
   The token only needs ``repo`` scope for private repos; public projects work with default scopes.

----

Fail CI Early
-------------

CI builds should stop the moment restrictive or incompatible dependencies sneak in.

**Fail on restrictive licenses:**

.. code-block:: bash

   feluda --fail-on-restrictive

Feluda returns a failure when it sees entries from the restrictive list, making CI pipelines halt.

**Fail on incompatible licenses:**

.. code-block:: bash

   feluda --fail-on-incompatible

Feluda exits with failure if any dependency violates the compatibility matrix.

**Options:**

.. list-table::
   :header-rows: 1
   :widths: 30 70

   * - Flag
     - Description
   * - ``--fail-on-restrictive``
     - Exit non-zero when restrictive licenses are found
   * - ``--fail-on-incompatible``
     - Exit non-zero when incompatible licenses are found

**Files Feluda can't read:**

A manifest or lockfile that can't be parsed, for example because of leftover merge conflict markers, is named on stderr with the reason. So is a ``Cargo.toml`` when ``cargo metadata`` fails. With either flag Feluda then exits non-zero, even if it could read the other projects in the directory.
