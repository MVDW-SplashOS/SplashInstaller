# make           release build
# make test      every test (unit, GUI under Xvfb, root e2e on loop devices)
#                with the 100% coverage gate
# make test-user the same without root (no e2e, no gate)
# make coverage  HTML report in target/llvm-cov/html after `make test`

.PHONY: all test test-user coverage

all:
	cargo build --release

test:
	scripts/test.sh

test-user:
	scripts/test.sh --no-e2e

coverage:
	cargo llvm-cov report --html
