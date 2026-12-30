CONFORM = target/debug/conform

.PHONY: all sources oracle oracle-reset build prefix prefix-next package test lint audit conform next status brief \
	claim unit land sweep pure pure-matrix matrix verify linux

all: prefix

# Setup, once per machine.
sources:
	sh scripts/sources.sh

oracle: sources
	sh scripts/oracle.sh

oracle-reset:
	sh scripts/oracle.sh --reset

# Build and local checks.
build:
	cargo build -q --workspace

prefix:
	sh scripts/prefix.sh

prefix-next:
	sh scripts/prefix.sh next

# Package one staged prefix: make package PREFIX=<dir> TRIPLE=<triple> OUT=<dir> [TOOLCHAIN=<text>]
package:
	sh scripts/package.sh $(PREFIX) $(TRIPLE) $(OUT) $(TOOLCHAIN)

test:
	cargo test -q --workspace

lint: build
	CARGO_BUILD_WARNINGS=deny cargo check -q --workspace --all-targets
	CARGO_BUILD_WARNINGS=deny cargo check -q -p xgit-cli --all-targets --features breaking-changes
	$(CONFORM) lint
	$(CONFORM) audit

# Work allocation.
next status: build
	@$(CONFORM) $@

brief: build
	@$(CONFORM) brief $(UNIT)

claim:
	@sh scripts/claim.sh $(UNIT)

# A lane's acceptance check.
unit: test prefix
	CARGO_BUILD_WARNINGS=deny cargo check -q --workspace --all-targets
	$(CONFORM) unit $(UNIT)

# Coordinator only.
land:
	sh scripts/land.sh $(UNIT) $(LAND_FLAGS)

conform: prefix
	$(CONFORM) run

sweep: prefix prefix-next
	$(CONFORM) run --allow-debt --accept
	$(CONFORM) run --profile alt --allow-debt --accept
	$(CONFORM) run --profile next --allow-debt --accept

pure: prefix
	$(CONFORM) run --pure --accept

# The nine-cell pure matrix: every platform and profile's score, and this platform's sweep.
matrix: build
	@$(CONFORM) matrix

pure-matrix: prefix prefix-next
	$(CONFORM) pure-matrix

# Any conform command on Linux, in a container: make linux LINUX_RUN="self-check".
LINUX_RUN = run --pure
linux:
	sh scripts/linux.sh $(LINUX_RUN)

verify: test lint conform
