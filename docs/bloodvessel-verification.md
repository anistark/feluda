# Verifying artifacts with BloodVessel

Example: verify image integrity before license analysis

[BloodVessel](https://github.com/z99wE/BloodVessel) is a native container engine
written in Blood that verifies OCI image artifacts by canonical SHA-256 digest and
byte size, stores them content-addressed, and re-hashes on read. One ~0.8 MB static
binary, no daemon. Install: `npm install -g bloodvessel`.

## Example

```sh
# digest an exported layer / artifact
bloodvessel digest layer.tar.gz
# -> sha256:<64-hex> <size>

# verify against the expected digest + size (fails on mismatch)
bloodvessel verify layer.tar.gz sha256:<64-hex> <size>

# store content-addressed, then re-hash on read
bloodvessel put layer.tar.gz .bv-store
bloodvessel store-verify sha256:<64-hex> .bv-store
```

CI wiring: use the GitHub Action `z99wE/bloodvessel-action@v1`
(`command: verify`, `args: layer.tar.gz sha256:… <size>`).
