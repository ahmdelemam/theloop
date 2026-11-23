# GitOps deployment

The same Kustomize overlays run on a local k3d cluster and on staging or
production. `docker compose` stays the fast Restate-only path.

```
deploy/
├── base/app/            # namespace, Restate HelmRelease, worker, register Job
├── base/sandbox-rbac/   # future Kubernetes Job sandbox (not used by the binary yet)
├── overlays/local/      # k3d registry image, docker socket, LoadBalancer
├── overlays/staging/
├── overlays/production/ # 2 worker replicas, larger Restate disk
├── clusters/            # Flux Kustomization per environment
└── k3d/cluster.yaml
```

## Local cluster

Tools: k3d, kubectl, flux, kustomize. Docker must be running.

```bash
make cluster-up      # registry :5111, then k3d, then flux bootstrap
make cluster-down    # deletes the cluster; keeps the registry
make manifests       # kustomize build every overlay (no cluster)
```

`make cluster-up` runs `flux bootstrap github` and needs `GITHUB_TOKEN`.
The bootstrap path is `deploy/clusters/local`. The script then applies
`deploy/clusters/local/the-loop.yaml`, which reconciles
`deploy/overlays/local` with `prune: true`.

Build and push the worker into the k3d registry (this machine has no
Docker, so this is the operator command, not a checked result):

```bash
docker build -t k3d-the-loop-registry.localhost:5111/the-loop-worker:dev .
docker push k3d-the-loop-registry.localhost:5111/the-loop-worker:dev
flux reconcile kustomization the-loop --with-source
```

Restate ingress is `http://localhost:8080` and admin is
`http://localhost:9070` when the local overlay's LoadBalancer is up.
Create the API-key secret before the worker can become Ready:

```bash
kubectl -n the-loop create secret generic the-loop-secrets \
  --from-literal=commandcode_api_key="$COMMANDCODE_API_KEY"
```

## What is pinned

Restate chart and image `1.6.2` (`oci://ghcr.io/restatedev/restate-helm`).
The register Job uses `restate-cli:1.6.2` and does not pass `--force`
except in the local overlay. Worker images:

| overlay    | image |
|------------|-------|
| local      | `k3d-the-loop-registry.localhost:5111/the-loop-worker:dev` |
| staging    | `ghcr.io/ahmdelemam/the-loop-worker:staging` |
| production | `ghcr.io/ahmdelemam/the-loop-worker:latest` |

GitHub Actions (`.github/workflows/images.yml`) pushes the GHCR tags on
`main`. It was not run from this environment.

## Secrets

Do not commit API keys. Two supported patterns:

**SOPS + age.** `.sops.yaml` matches `deploy/clusters/*/secrets.enc.yaml`
and encrypts `stringData`. Replace the `age:` recipient with your public
key (`age-keygen -o age.key`, commit only the public key). Then:

```bash
sops -e deploy/clusters/local/secrets.example.yaml > deploy/clusters/local/secrets.enc.yaml
```

Flux decrypts that file when the cluster has the matching age private key.
See <https://fluxcd.io/flux/guides/mozilla-sops/>.

**External Secrets.** `deploy/examples/externalsecret.yaml` is a
ClusterSecretStore plus an ExternalSecret that materializes
`the-loop-secrets`. It is not included in the overlays. Point the store
at your provider and add the file to the overlay when you want it applied.

`secrets.example.yaml` is a placeholder, not a credential.

## Not implemented

The worker binary has `docker` and `local_fs` sandbox backends. The
production overlay does not mount a Docker socket and does not set a
`kubernetes` backend, because that backend does not exist yet. The
sandbox Role is reserved for it. k3d, Flux bootstrap, and image builds
were not executed here (no Docker).
