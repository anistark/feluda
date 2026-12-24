# Julia Example Project for Feluda

This is an example Julia project designed to test Feluda's license analysis
for Julia packages.

## Dependencies

- **HTTP** — HTTP client and server (brings in `MbedTLS`, `OpenSSL`, `URIs`, ...)
- **JSON** — JSON parsing
- **DataStructures** — collections (brings in `OrderedCollections`)

## Project Files

- `Project.toml` — direct dependency declarations
- `Manifest.toml` — the environment Pkg resolved, with every direct and
  transitive package at an exact version and git tree hash

Feluda does not resolve Julia dependencies itself. It reads `Manifest.toml`
(for a workspace member, the one at the workspace root), finds each package
where Pkg installed it (`~/.julia/packages`, or the depots in
`JULIA_DEPOT_PATH`) and reads the license file there.

A package that is not installed is read from the tarball the Julia package
server (`JULIA_PKG_SERVER`, `https://pkg.julialang.org` by default) serves for
the exact tree hash in the manifest, which is what `Pkg.instantiate` would
download. A package the server does not have falls back to its repository,
taken from the manifest (`repo-url`) or from a registry in the depot.

Standard libraries are reported too. Their license is read from the Julia
installation (`JULIA_BINDIR`, the `julia` on `PATH`, or juliaup's installs);
a stdlib without its own license file is part of Julia and MIT.

JLL packages (`FFTW_jll`, `OpenBLAS_jll`, ...) are reported as `Unknown`.
Their own license covers only the Julia wrapper, usually MIT, while the
prebuilt binary they install can be under another license, GPL included.

## Testing with Feluda

```sh
# Install the packages so their licenses can be read locally
julia --project=examples/julia-example -e 'using Pkg; Pkg.instantiate()'

# From the repository root
feluda --path examples/julia-example
```
