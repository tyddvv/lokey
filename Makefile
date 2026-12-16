.PHONY: all build release profile check fmt fmt-check clippy test doc deny verify clean

CARGO ?= cargo

all: build

build:
	$(CARGO) build --workspace

release:
	$(CARGO) build --workspace --release

profile:
	$(CARGO) build --workspace --profile profiling

check:
	$(CARGO) check --workspace --all-targets --all-features

fmt:
	$(CARGO) fmt --all

fmt-check:
	$(CARGO) fmt --all -- --check

clippy:
	./run_clippy.sh

test:
	$(CARGO) test --workspace --all-targets

doc:
	RUSTDOCFLAGS="-D warnings" $(CARGO) doc --workspace --no-deps

deny:
	$(CARGO) deny check

verify: fmt-check clippy test doc

clean:
	$(CARGO) clean
