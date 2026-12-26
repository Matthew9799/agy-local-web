# Canonical developer & agent command entry points for agy-local-web.
# Ensure cargo is on PATH: export PATH="$$HOME/.cargo/bin:$$PATH"

.PHONY: check-fast check-full gen-contracts lint test-js test-py standards install-hooks

PYTHON := $(shell [ -x .venv/bin/python ] && echo .venv/bin/python || echo python3)
PYTEST := $(shell [ -x .venv/bin/pytest ] && echo .venv/bin/pytest || echo pytest)
CARGO_TARGET_DIR ?= target-agent

standards:
	$(PYTHON) scripts/check_repo_standards.py

gen-contracts:
	CARGO_TARGET_DIR=$(CARGO_TARGET_DIR) UPDATE_CONTRACTS=1 cargo test --locked --test test_contracts test_generated_contracts_js_and_dts_are_up_to_date

lint:
	cargo fmt --check
	CARGO_TARGET_DIR=$(CARGO_TARGET_DIR) cargo clippy --all-targets --locked -- \
		-D warnings \
		-D clippy::dbg_macro \
		-D clippy::todo \
		-D clippy::unimplemented \
		-D clippy::undocumented_unsafe_blocks \
		-D clippy::await_holding_lock
	npm run lint

test-js:
	npm test
	npm run coverage:check

test-py:
	$(PYTHON) -m py_compile salvage.py web_search_mcp.py scripts/check_repo_standards.py
	$(PYTHON) scripts/test_salvage.py
	$(PYTEST) tests/test_ui.py tests/test_web_search_mcp.py tests/test_final_review_py.py tests/test_round5_py.py -v

check-fast: standards lint test-js test-py
	@echo "✓ check-fast passed"

check-full: check-fast
	CARGO_TARGET_DIR=$(CARGO_TARGET_DIR) cargo nextest run --locked
	@echo "✓ check-full passed"

install-hooks:
	chmod +x .githooks/pre-commit
	git config core.hooksPath .githooks
	@echo "✓ Installed .githooks/pre-commit"
