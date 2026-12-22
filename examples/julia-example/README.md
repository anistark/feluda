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

Feluda does not resolve Julia dependencies itself. It reads `Manifest.toml`,
finds each package where Pkg installed it (`~/.julia/packages`, or the depots
in `JULIA_DEPOT_PATH`) and reads the license file there. Standard libraries
that ship with Julia are not reported.

A package that is not installed is looked up through its repository, taken
from the manifest (`repo-url`) or from a registry in the depot.

## Testing with Feluda

```sh
# Install the packages so their licenses can be read locally
julia --project=examples/julia-example -e 'using Pkg; Pkg.instantiate()'

# From the repository root
feluda --path examples/julia-example
```
