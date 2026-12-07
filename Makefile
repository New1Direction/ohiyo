BUN ?= bun

.PHONY: help dev install check test build e2e clean

help:
	@echo "Ohiyo developer tasks:"
	@echo "  make install   Install client and worker dependencies and fetch Cargo crates"
	@echo "  make dev       Start local server (:3000) and Vite client (:1420)"
	@echo "  make check     Run client lint/typecheck, server fmt/clippy, and static site checks"
	@echo "  make test      Run client unit tests, worker tests, infra tests, and server tests"
	@echo "  make build     Build client production bundle and server release binary"
	@echo "  make e2e       Run browser E2E suites (requires running server :3000 & client :1420)"
	@echo "  make clean     Remove build outputs and temporary test uploads"

install:
	cd client && "$(BUN)" install --frozen-lockfile
	cd worker && npm ci
	cd server && cargo fetch --locked

dev:
	BUN="$(BUN)" bash scripts/dev.sh

check:
	cd client && "$(BUN)" run lint && "$(BUN)" run typecheck
	cd server && cargo fmt --check && cargo clippy --all-targets --locked -- -D warnings
	python3 scripts/site-scenery.py --check
	python3 scripts/site-version.py --check
	bash -n scripts/dev.sh scripts/backup-restore-drill.sh infra/selfhost/backup.sh

test:
	cd client && "$(BUN)" run test:unit
	cd worker && npm test
	python3 -B -m unittest discover -s infra/selfhost -p 'test_*.py' -v
	cd server && cargo test --locked

build:
	cd client && "$(BUN)" run build
	cd server && cargo build --locked

e2e:
	node e2e/run.mjs

clean:
	rm -rf client/dist server/uploads server/import-uploads /tmp/kikka-shots
