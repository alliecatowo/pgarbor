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

.PHONY: all clean

all: $(HOST_BIN) $(EXT_LIBS)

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
	rm -rf $(BUILD_DIR)
