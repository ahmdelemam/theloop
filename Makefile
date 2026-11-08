.PHONY: build test lint fmt compose-up compose-down cluster-up cluster-down

build:
	cargo build --workspace

test:
	cargo test --workspace

lint:
	cargo clippy --workspace -- -D warnings

fmt:
	cargo fmt --all -- --check

compose-up:
	docker compose up -d --wait

compose-down:
	docker compose down

cluster-up:
	bash deploy/scripts/k3d-create.sh

cluster-down:
	k3d cluster delete the-loop
