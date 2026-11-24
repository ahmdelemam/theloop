.PHONY: build test lint fmt compose-up compose-down cluster-up cluster-down manifests

build:
	cargo build --workspace

test:
	cargo test --workspace

lint:
	cargo clippy --workspace -- -D warnings

fmt:
	cargo fmt --all -- --check

compose-up:
	bash deploy/scripts/restate-identity.sh
	docker compose up -d --wait

compose-down:
	docker compose down

cluster-up:
	bash deploy/scripts/k3d-create.sh
	bash deploy/scripts/flux-bootstrap-local.sh

cluster-down:
	bash deploy/scripts/k3d-delete.sh

manifests:
	bash deploy/scripts/render.sh
