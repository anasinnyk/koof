# Developing koof

[AGENTS.md](../../AGENTS.md) describes the repository layout, conventions and the
checks to run before committing.

## Regenerate a provider

```sh
scripts/regen.sh cloudflare      # code, CRDs, RBAC, e2e tests and the provider README
scripts/check-generated.sh       # fails if generated files are stale
scripts/check.sh                 # everything CI checks except e2e
```

## Coverage

```sh
scripts/coverage.sh                # line coverage of koof and koof-gen
```

The devenv shell provides `cargo-llvm-cov` and points `LLVM_COV` / `LLVM_PROFDATA`
at the LLVM of its `rustc`. Elsewhere: `cargo install cargo-llvm-cov` and
`rustup component add llvm-tools-preview`. CI runs the script on
every push; on `main` it publishes the badge JSON to the `badges` branch, which the
README badges read through [shields.io](https://shields.io/badges/endpoint-badge).

## End-to-end tests

`x-kube-resource.test` in an overlay gives a resource a fixture: `forProvider`
values for a test object and, optionally, the fields an `update` step changes.
`koof-gen` turns each resource with a fixture (and create + delete operations)
into a [chainsaw](https://kyverno.github.io/chainsaw) test in
`crates/providers/<name>/e2e/generated/`: create it together with everything it
references, wait for `Ready`, update, delete.

```sh
scripts/e2e.sh [provider...]     # kind cluster koof-e2e, controller + fake API on the host
```

The controller talks to `koof::fake`, an in-memory API built from the same
descriptors (the `koof-<provider>-fake` binary, built with the `fake` feature),
instead of the real provider.

## Images

```sh
docker build --build-arg PROVIDER=cloudflare -t koof-cloudflare .
```

Released images: `ghcr.io/anasinnyk/koof-<provider>:<version>` (and `latest`). A pull
request labelled `release` publishes `<version>-alpha.pr<number>.<run>`.

Binaries are built with `cargo auditable`, so the SPDX SBOM that BuildKit attaches
to each image lists the Rust crates in it. The workflow signs the images and the
SBOM attestations keylessly with cosign:

```sh
IMAGE=ghcr.io/anasinnyk/koof-cloudflare:<version>
ID='^https://github.com/anasinnyk/koof/.github/workflows/images.yml@'
cosign verify --certificate-identity-regexp "$ID" \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com "$IMAGE"
AMD64=$(docker buildx imagetools inspect --raw "$IMAGE" \
  | jq -r '.manifests[] | select(.platform.architecture == "amd64") | .digest')
cosign verify-attestation --type spdxjson --certificate-identity-regexp "$ID" \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com "${IMAGE%:*}@$AMD64"
```

## Release

Push a tag `v<version>` matching `workspace.package.version` in `Cargo.toml`. The
release workflow publishes `koof` and `koof-gen` to crates.io (secret
`CARGO_REGISTRY_TOKEN`), pushes the provider images and creates the GitHub release
with `koof-<provider>.yaml` install bundles pinned to the version, plus
`koof-<provider>-<version>-linux-<arch>.spdx.json` SBOMs and their cosign
`.sigstore.json` bundles (`cosign verify-blob --bundle`).
