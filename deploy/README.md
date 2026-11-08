# GitOps deployment (k3d local, Flux)

Phase 0 establishes the layout; Phase 10 fills in the manifests.

```
deploy/
├── base/                  # Kustomize base (deployments, services, RBAC)
├── overlays/local/        # k3d local overlay (Docker sandbox, ingress)
└── k3d/cluster.yaml       # k3d cluster spec for `make cluster-up`
```

Tools (see phase-10-gitops-k3d.md):
- k3d  — K3s in Docker
- flux — GitOps reconciliation
- kubectl
- sops + age — encrypted secrets in git
