# Phase 10 — GitOps Deployment & Local k3d Cluster

**Depends on:** [Phase 0](phase-00-scaffold.md), [Phase 8](phase-08-production.md) (container images)  
**Blocks:** none (deployment track; can parallelize after Phase 3)  
**Estimated effort:** 4–6 days

## Goals

Deploy the-loop to Kubernetes using **GitOps** so the **same manifests** run locally (k3d) and in staging/production. No snowflake `docker compose`-only path for integration testing — k3d is the local cluster; compose remains optional for fast Restate-only dev.

## Acceptance criteria

- [ ] `deploy/` directory with Kustomize base + overlays (`local`, `staging`, `production`)
- [ ] Flux CD bootstrapped to this repo (`clusters/local` path)
- [ ] k3d cluster script creates cluster + local registry
- [ ] Restate, worker, sandbox namespace deploy via Flux from git
- [ ] Secrets via SOPS + age (encrypted in git) or ExternalSecrets pattern documented
- [ ] `make cluster-up` / `make cluster-down` documented
- [ ] CI builds images → pushes to GHCR → Flux reconciles (image automation optional v2)

---

## Why GitOps + k3d (not only docker compose)

| Approach | Problem for production agents |
|----------|------------------------------|
| **docker compose only** | Does not test K8s networking, RBAC, pod restarts, or sandbox Jobs |
| **Manual kubectl apply** | Drift; not reproducible; no audit trail |
| **GitOps (Flux)** | Git = source of truth; cluster reconciles automatically; same PR deploys local + prod |
| **k3d** | Full Kubernetes API on laptop in seconds; built-in registry; multi-node optional |

References:
- [Flux get started](https://fluxcd.io/flux/get-started/)
- [k3d documentation](https://k3d.io/)
- [Local Flux + k3d guide](https://oneuptime.com/blog/post/2026-03-13-how-to-set-up-a-local-flux-test-environment-with-k3d/view)

**Why Flux over Argo CD (for v1):** Flux is CNCF-graduated, native Kustomize/Helm/OCI, strong multi-repo patterns. Either works; we pick Flux for Kustomize-first layout. ADR-006 documents choice.

---

## Repository layout (`deploy/`)

```
deploy/
├── README.md                    # how to bootstrap local cluster
├── clusters/
│   ├── local/                   # k3d overlay — Flux watches this path
│   │   ├── flux-system/         # bootstrap-generated
│   │   ├── kustomization.yaml   # points to ../../overlays/local
│   │   └── secrets.enc.yaml     # SOPS-encrypted (optional in local)
│   ├── staging/                 # future: cloud cluster
│   └── production/
├── base/                        # shared manifests
│   ├── namespace.yaml
│   ├── restate/
│   │   ├── deployment.yaml
│   │   ├── service.yaml
│   │   └── kustomization.yaml
│   ├── worker/
│   │   ├── deployment.yaml
│   │   ├── service.yaml
│   │   ├── configmap.yaml       # non-secret config
│   │   └── kustomization.yaml
│   └── sandbox-rbac/
│       ├── namespace.yaml
│       ├── serviceaccount.yaml
│       └── role.yaml            # for future K8s Job sandbox backend
├── overlays/
│   ├── local/
│   │   ├── kustomization.yaml
│   │   ├── patches/
│   │   │   ├── worker-replicas.yaml    # 1 replica
│   │   │   └── image-pull-policy.yaml  # Always for local registry
│   │   └── config/
│   │       ├── llm.yaml                  # ConfigMap from config/llm.yaml
│   │       └── sandbox.yaml
│   ├── staging/
│   └── production/
├── sandbox-image/               # Dockerfile for agent sandbox container
│   └── Dockerfile
└── scripts/
    ├── k3d-create.sh
    ├── k3d-delete.sh
    └── flux-bootstrap-local.sh
```

**Why Kustomize base + overlays:** DRY manifests; `local` differs only in image registry URL and replicas; `production` adds resources/affinity — standard GitOps pattern.

---

## k3d local cluster

### Why k3d features we enable

| Feature | Why |
|---------|-----|
| **Local registry** (`k3d-registry.localhost:5111`) | Push worker/sandbox images without Docker Hub; Flux pulls from in-cluster registry |
| **Port map `8080:80@loadbalancer`** | Restate ingress reachable at `localhost:8080` like compose |
| **Disable Traefik** (k3d arg) | We expose Restate via LoadBalancer/NodePort explicitly — fewer conflicts |
| **1 server + 1 agent** | Enough for Restate + worker + test sandboxes; scale agents for parallel tests |

### `scripts/k3d-create.sh`

```bash
#!/usr/bin/env bash
set -euo pipefail

# Why: named registry persists across cluster recreates
k3d registry create the-loop-registry.localhost --port 5111 2>/dev/null || true

# Why: config file = reproducible cluster (committed to git)
k3d cluster create the-loop \
  --config deploy/k3d/cluster.yaml \
  --registry-use k3d-the-loop-registry.localhost:5111

kubectl config use-context k3d-the-loop
```

### `deploy/k3d/cluster.yaml`

```yaml
apiVersion: k3d.io/v1alpha5
kind: Simple
metadata:
  name: the-loop
servers: 1
agents: 1
ports:
  - port: 8080:80
    nodeFilters:
      - loadbalancer
registries:
  create:
    name: the-loop-registry.localhost
    host: "0.0.0.0"
    hostPort: "5111"
options:
  k3d:
    wait: true
  k3s:
    extraArgs:
      - arg: --disable=traefik
        nodeFilters:
          - server:*
```

---

## Flux bootstrap

### Why bootstrap to this repo (monorepo)

Application code and deployment manifests live together initially. Flux watches `deploy/clusters/local/` — when manifests change on `main`, cluster reconciles.

For multi-cluster later: split `fleet-infra` repo pattern (Flux docs) — `clusters/production` in fleet repo points to the-loop manifests as OCI or git submodule.

### Bootstrap command (document in deploy/README.md)

```bash
# Prerequisites: flux CLI, kubectl, k3d cluster running
export GITHUB_TOKEN=...
flux bootstrap github \
  --owner=ahmdelemam \
  --repository=the-loop \
  --branch=main \
  --path=deploy/clusters/local \
  --personal
```

**Why `--personal`:** Matches single-user repo; switch to org when needed.

### Flux Kustomization for the-loop app

```yaml
# deploy/clusters/local/the-loop-kustomization.yaml
apiVersion: kustomize.toolkit.fluxcd.io/v1
kind: Kustomization
metadata:
  name: the-loop
  namespace: flux-system
spec:
  interval: 10m
  path: ./deploy/overlays/local
  prune: true
  sourceRef:
    kind: GitRepository
    name: flux-system
  healthChecks:
    - apiVersion: apps/v1
      kind: Deployment
      name: the-loop-worker
      namespace: the-loop
```

**Why `prune: true`:** Removed manifests disappear from cluster — prevents orphan resources.

---

## Workloads

### Restate in Kubernetes

**Why Helm or raw manifests:** Restate publishes container images; we pin `docker.restate.dev/restatedev/restate:1.6` in deployment.

Key env:
- Persistent volume for Restate data (local: `emptyDir` ok; prod: PVC)
- Service `ClusterIP` for worker registration
- Ingress or LoadBalancer for ingress `:8080`

Worker registers via init container or Job:

```bash
restate deployments register http://the-loop-worker.the-loop.svc:9080 --force --yes
```

**Why init Job:** Registration must happen after worker pod is ready; Job retries.

### Worker deployment

```yaml
env:
  - name: LLM_PROVIDER
    valueFrom:
      configMapKeyRef:
        name: the-loop-config
        key: llm.provider
  - name: DATAROBOT_API_KEY
    valueFrom:
      secretKeyRef:
        name: the-loop-secrets
        key: datarobot_api_key
  - name: SANDBOX_BACKEND
    value: docker  # or kubernetes when using Job sandbox
volumeMounts:
  - name: docker-sock
    mountPath: /var/run/docker.sock  # why: DockerSandboxBackend from pod
```

**Why Docker socket mount (local k3d):** Worker uses `DockerSandboxBackend` without implementing K8s Job sandbox yet. **Production overlay** should switch to `kubernetes` backend + RBAC — no socket mount.

### ConfigMaps from repo config

Flux Kustomize `configMapGenerator` embeds `config/llm.yaml` and `config/sandbox.yaml`:

**Why ConfigMap not env-only:** Full structured config; matches figment load in app.

---

## Secrets (GitOps-safe)

### Why SOPS + age

- Secrets encrypted **in git** — GitOps remains complete
- Flux [SOPS integration](https://fluxcd.io/flux/guides/mozilla-sops/) decrypts in cluster
- Local dev: `sops -d secrets.enc.yaml | kubectl apply -f -` or Flux with age key in cluster

```yaml
# .sops.yaml at repo root
creation_rules:
  - path_regex: deploy/clusters/.*/secrets.*\.yaml$
    encrypted_regex: ^(data|stringData)$
    age: age1....  # public key in git; private key only on developer machine + cluster
```

**Never commit:** `.env`, age private key, raw API tokens.

---

## Image build & push flow

```mermaid
flowchart LR
  Dev[Developer push] --> GHA[GitHub Actions]
  GHA --> GHCR[ghcr.io images]
  GHA --> K3DReg[k3d registry local]
  Flux[Flux] --> GHCR
  Flux --> Cluster[k3d cluster]
```

### Why GHCR

- Free for public repos; same registry for local (mirror) and cloud
- `image.repository` in Kustomize overlay per environment

### Local dev loop

```bash
# 1. Create cluster
make cluster-up

# 2. Build and push to k3d registry
docker build -t k3d-the-loop-registry.localhost:5111/the-loop-worker:dev .
docker push k3d-the-loop-registry.localhost:5111/the-loop-worker:dev

# 3. Flux reconciles (or commit manifest image tag)
flux reconcile kustomization the-loop --with-source

# 4. Run CLI against cluster ingress
the-loop run --ingress http://localhost:8080 "..."
```

---

## docker compose vs k3d

| Mode | When | Why |
|------|------|-----|
| **docker compose** | Fast harness hacking (Phase 0–3) | No k8s overhead; Restate + worker only |
| **k3d + Flux** | Integration tests, sandbox, GitOps validation | Production parity |
| **Cloud cluster** | Staging/prod | Same `deploy/overlays/production` |

Compose file **stays** for quick dev; GitOps is the **authoritative** deployment path.

---

## CI additions (GitHub Actions)

```yaml
# .github/workflows/cluster-e2e.yml (nightly or label-triggered)
jobs:
  k3d-e2e:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
      - run: ./deploy/scripts/k3d-create.sh
      - run: docker build -t worker:test . && k3d image import worker:test -c the-loop
      - run: kubectl apply -k deploy/overlays/local  # or flux install
      - run: ./scripts/wait-for-worker.sh && cargo test --test e2e_k8s
      - run: ./deploy/scripts/k3d-delete.sh
```

**Why k3d in CI:** Catches manifest errors before production; validates GitOps path.

---

## Makefile targets

```makefile
cluster-up:
	./deploy/scripts/k3d-create.sh
	./deploy/scripts/flux-bootstrap-local.sh

cluster-down:
	./deploy/scripts/k3d-delete.sh

deploy-local:
	flux reconcile kustomization the-loop --with-source

images-local:
	docker build -f Dockerfile -t k3d-the-loop-registry.localhost:5111/the-loop-worker:dev .
	docker push k3d-the-loop-registry.localhost:5111/the-loop-worker:dev
```

---

## Phase 0/8 updates required

- Phase 0: add `deploy/` skeleton, `Makefile`, document `brew install k3d flux`
- Phase 8: Dockerfile tags for GHCR; CI build push; reference this phase for k8s manifests

---

## Risks

| Risk | Mitigation |
|------|------------|
| Docker.sock in pod insecure | Local overlay only; prod uses K8s Job sandbox |
| Flux bootstrap complexity | Script + deploy/README; optional compose fallback |
| Restate on K8s less documented | Follow Restate docs; pin version; PVC for state |

## Next

After Phase 10, deployment is GitOps-ready for any Kubernetes (EKS, GKE, on-prem) by adding overlay — no application code changes.

→ [00-master-plan.md](00-master-plan.md)
