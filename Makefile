# Rust core: `cargo test`. The C tests/bench link against the Rust staticlib
# to check that the C ABI in include/flashio.h still behaves like before.
CC      ?= cc
CFLAGS  ?= -std=c11 -O1 -g -Wall -Wextra -Wpedantic
SAN     ?= -fsanitize=address,undefined -fno-omit-frame-pointer
BUILD    = .build-c
UNAME   := $(shell uname -s)
ifeq ($(UNAME),Linux)
LIBS     = -lpthread -ldl -lm
else
LIBS     = -lpthread
endif

.PHONY: test test-c bench xcframework clean
test:
	cargo test

test-c: $(BUILD)/test_flashio
	./$(BUILD)/test_flashio

$(BUILD)/test_flashio: FORCE
	cargo build
	@mkdir -p $(BUILD)
	$(CC) $(CFLAGS) $(SAN) -Iinclude tests/c/test_flashio.c target/debug/libflashio.a -o $@ $(LIBS)

bench: $(BUILD)/bench
	./$(BUILD)/bench

$(BUILD)/bench: FORCE
	cargo build --release
	@mkdir -p $(BUILD)
	$(CC) -std=c11 -O2 -Iinclude tests/c/bench.c target/release/libflashio.a -o $@ $(LIBS)

xcframework:
	./scripts/build-xcframework.sh

clean:
	cargo clean
	rm -r -f $(BUILD) build

FORCE:
