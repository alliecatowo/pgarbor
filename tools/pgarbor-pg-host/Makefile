UNAME_S := $(shell uname -s)
BUILD_DIR ?= build

CFLAGS := -std=c11 -O2 -Wall -Wextra -Werror

ifeq ($(UNAME_S),Darwin)
  CC ?= clang
  DLSUFFIX := .dylib
  HOST_LDFLAGS := -Wl,-export_dynamic
  EXT_LDFLAGS := -dynamiclib -undefined dynamic_lookup
else
  CC ?= cc
  DLSUFFIX := .so
  HOST_LDFLAGS := -rdynamic -ldl
  EXT_LDFLAGS := -shared -fPIC
endif

HOST_BIN := $(BUILD_DIR)/pgarbor-pg-host
EXT_LIBS := \
  $(BUILD_DIR)/sample_ext$(DLSUFFIX) \
  $(BUILD_DIR)/bad_magic_ext$(DLSUFFIX) \
  $(BUILD_DIR)/hook_ext$(DLSUFFIX)

.PHONY: all test-asan clean

all: $(HOST_BIN) $(EXT_LIBS)

ASAN_BUILD_DIR ?= $(BUILD_DIR)-asan
ASAN_FLAGS := -fsanitize=address,undefined -fno-omit-frame-pointer -g
ASAN_HOST_BIN := $(ASAN_BUILD_DIR)/pgarbor-pg-host
ASAN_EXT_LIBS := \
  $(ASAN_BUILD_DIR)/sample_ext$(DLSUFFIX) \
  $(ASAN_BUILD_DIR)/bad_magic_ext$(DLSUFFIX) \
  $(ASAN_BUILD_DIR)/hook_ext$(DLSUFFIX)

test-asan: $(ASAN_HOST_BIN) $(ASAN_EXT_LIBS)
	@echo "Built ASan/UBSan C11 host and test extensions in $(ASAN_BUILD_DIR)"
	@if $(ASAN_HOST_BIN) 2>/dev/null; then \
		echo "ERROR: expected non-zero exit without --socket" >&2; exit 1; \
	fi
	@echo "ASan/UBSan smoke check passed"

$(ASAN_BUILD_DIR):
	mkdir -p $(ASAN_BUILD_DIR)

$(ASAN_HOST_BIN): pgarbor_pg_host.c pg18_abi.h | $(ASAN_BUILD_DIR)
	$(CC) $(CFLAGS) $(ASAN_FLAGS) -o $@ pgarbor_pg_host.c $(HOST_LDFLAGS)

$(ASAN_BUILD_DIR)/sample_ext$(DLSUFFIX): test_ext/sample_ext.c pg18_abi.h | $(ASAN_BUILD_DIR)
	$(CC) $(CFLAGS) $(ASAN_FLAGS) -fPIC $(EXT_LDFLAGS) -o $@ test_ext/sample_ext.c

$(ASAN_BUILD_DIR)/bad_magic_ext$(DLSUFFIX): test_ext/bad_magic_ext.c pg18_abi.h | $(ASAN_BUILD_DIR)
	$(CC) $(CFLAGS) $(ASAN_FLAGS) -fPIC $(EXT_LDFLAGS) -o $@ test_ext/bad_magic_ext.c

$(ASAN_BUILD_DIR)/hook_ext$(DLSUFFIX): test_ext/hook_ext.c pg18_abi.h | $(ASAN_BUILD_DIR)
	$(CC) $(CFLAGS) $(ASAN_FLAGS) -fPIC $(EXT_LDFLAGS) -o $@ test_ext/hook_ext.c

$(BUILD_DIR):
	mkdir -p $(BUILD_DIR)

$(HOST_BIN): pgarbor_pg_host.c pg18_abi.h | $(BUILD_DIR)
	$(CC) $(CFLAGS) -o $@ pgarbor_pg_host.c $(HOST_LDFLAGS)

$(BUILD_DIR)/sample_ext$(DLSUFFIX): test_ext/sample_ext.c pg18_abi.h | $(BUILD_DIR)
	$(CC) $(CFLAGS) -fPIC $(EXT_LDFLAGS) -o $@ test_ext/sample_ext.c

$(BUILD_DIR)/bad_magic_ext$(DLSUFFIX): test_ext/bad_magic_ext.c pg18_abi.h | $(BUILD_DIR)
	$(CC) $(CFLAGS) -fPIC $(EXT_LDFLAGS) -o $@ test_ext/bad_magic_ext.c

$(BUILD_DIR)/hook_ext$(DLSUFFIX): test_ext/hook_ext.c pg18_abi.h | $(BUILD_DIR)
	$(CC) $(CFLAGS) -fPIC $(EXT_LDFLAGS) -o $@ test_ext/hook_ext.c

clean:
	rm -rf $(BUILD_DIR) $(ASAN_BUILD_DIR)
