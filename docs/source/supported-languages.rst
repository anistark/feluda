:description: Programming languages and ecosystems supported by Feluda.

.. _supported-languages:

Supported Languages
===================

.. rst-class:: lead

   Feluda speaks multiple programming dialects fluently.

----

.. raw:: html

   <style>
     .lang-icons {
       display: grid;
       grid-template-columns: repeat(6, 1fr);
       gap: 32px 24px;
       justify-items: center;
       align-items: center;
       margin: 1.5rem auto;
       max-width: 600px;
     }
     .lang-icons img {
       width: 64px;
       height: 64px;
       object-fit: contain;
     }
     @media (max-width: 768px) {
       .lang-icons {
         grid-template-columns: repeat(4, 1fr);
         gap: 24px 20px;
         max-width: 400px;
       }
       .lang-icons img {
         width: 60px;
         height: 60px;
       }
     }
     @media (max-width: 480px) {
       .lang-icons {
         grid-template-columns: repeat(3, 1fr);
         gap: 20px 16px;
         max-width: 280px;
       }
       .lang-icons img {
         width: 56px;
         height: 56px;
       }
     }
   </style>
   <div class="lang-icons">
     <img src="../_static/icons/rust.png" alt="Rust">
     <img src="../_static/icons/go.svg" alt="Go">
     <img src="../_static/icons/python.svg" alt="Python">
     <img src="../_static/icons/javascript.svg" alt="JavaScript">
     <img src="../_static/icons/typescript.svg" alt="TypeScript">
     <img src="../_static/icons/nodejs.svg" alt="Node.js">
     <img src="../_static/icons/java.png" alt="Java">
     <img src="../_static/icons/c.svg" alt="C">
     <img src="../_static/icons/c++.svg" alt="C++">
     <img src="../_static/icons/r.svg" alt="R">
     <img src="../_static/icons/dotnet.svg" alt=".NET">
   </div>

----

Language Support Matrix
-----------------------

Feluda currently supports projects written in these ecosystems:

.. list-table::
   :header-rows: 1
   :widths: 25 35 40

   * - Language
     - Manifest Files
     - Notes
   * - Rust
     - ``Cargo.toml``, ``Cargo.lock``
     - Cargo package manager; Cargo workspaces supported
   * - Go
     - ``go.mod``, ``go.sum``, ``go.work``
     - Go modules and Go workspaces (``go.work``)
   * - Python
     - ``requirements.txt``, ``Pipfile``, ``pyproject.toml``
     - pip, pipenv, poetry; uv workspaces supported
   * - JavaScript / TypeScript
     - ``package.json``, ``package-lock.json``, ``pnpm-lock.yaml``
     - npm, pnpm, yarn, bun; npm/yarn/pnpm workspaces supported
   * - Node.js
     - ``package.json``, ``package-lock.json``, ``pnpm-lock.yaml``
     - npm, pnpm, yarn, bun; npm/yarn/pnpm workspaces supported
   * - C
     - ``configure.ac``, ``configure.in``, ``Makefile``
     - Libraries the build declares (``PKG_CHECK_MODULES``, ``AC_CHECK_LIB``, ``-l`` flags), plus what their pkg-config files require. A Makefile that links nothing reports nothing
   * - C++
     - ``vcpkg.json``, ``conanfile.txt``, ``conanfile.py``, ``CMakeLists.txt``, ``MODULE.bazel``
     - vcpkg, Conan, CMake, Bazel
   * - R
     - ``DESCRIPTION``, ``renv.lock``
     - CRAN packages
   * - Java (Maven)
     - ``pom.xml``
     - the local Maven repository, then Maven Central; resolves ``<dependencyManagement>`` and ``${properties}``
   * - Java (Gradle)
     - ``build.gradle``, ``build.gradle.kts``
     - the local Maven repository, then Maven Central; supports Groovy and Kotlin DSL, reads ``gradle.properties``
   * - .NET (C#/F#/VB)
     - ``*.csproj``, ``*.fsproj``, ``packages.config``
     - NuGet packages
   * - Ruby
     - ``Gemfile.lock``, ``Gemfile``
     - Bundler; ``Gemfile.lock`` carries the full resolved transitive set, licenses from RubyGems
   * - Julia
     - ``Project.toml``, ``Manifest.toml``
     - Pkg; ``Manifest.toml`` carries the resolved transitive set (a workspace member reads the manifest at the workspace root), licenses read from the installed packages in the depot (``JULIA_DEPOT_PATH``), then from the exact version on the Julia package server (``JULIA_PKG_SERVER``), then the package repository. Standard libraries are read from the Julia installation (``JULIA_BINDIR``, ``julia`` on ``PATH`` or juliaup). JLL packages are reported as ``Unknown``: their own license covers only the Julia wrapper, not the prebuilt binary

----

Language-Specific Scanning
--------------------------

Filter scans to a specific ecosystem using the ``--language`` flag:

.. code-block:: bash

   feluda --language rust
   feluda --language python
   feluda --language go
   feluda --language node
   feluda --language java      # Maven or Gradle auto-detected
   feluda --language maven     # Maven only
   feluda --language gradle    # Gradle only
   feluda --language c
   feluda --language cpp
   feluda --language dotnet
   feluda --language r
   feluda --language ruby
   feluda --language julia

----

.. note::

   Additional language ecosystems are under development. If you'd like Feluda to
   support a specific language or build tool, contributions are welcome!
