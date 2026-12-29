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
  $(BUILD_DIR)/hook_ext$(DLSUFFIX) \
  $(BUILD_DIR)/abi_v18_ext$(DLSUFFIX)

.PHONY: all test-asan clean

all: $(HOST_BIN) $(EXT_LIBS)

ASAN_BUILD_DIR ?= $(BUILD_DIR)-asan
ASAN_FLAGS := -fsanitize=address,undefined -fno-omit-frame-pointer -g
ASAN_HOST_BIN := $(ASAN_BUILD_DIR)/pgarbor-pg-host
ASAN_EXT_LIBS := \
  $(ASAN_BUILD_DIR)/sample_ext$(DLSUFFIX) \
  $(ASAN_BUILD_DIR)/bad_magic_ext$(DLSUFFIX) \
  $(ASAN_BUILD_DIR)/hook_ext$(DLSUFFIX) \
  $(ASAN_BUILD_DIR)/abi_v18_ext$(DLSUFFIX)

test-asan: $(ASAN_HOST_BIN) $(ASAN_EXT_LIBS)
	@echo "Built ASan/UBSan C11 host and test extensions in $(ASAN_BUILD_DIR)"
	@if $(ASAN_HOST_BIN) 2>/dev/null; then \
		echo "ERROR: expected non-zero exit without --socket" >&2; exit 1; \
	fi
	@printf '%s\n' \
	  'import json, os, socket, struct, subprocess, sys, tempfile' \
	  'host_bin, libdir, ext = sys.argv[1], sys.argv[2], sys.argv[3]' \
	  'def send(s, obj):' \
	  '    data = json.dumps(obj).encode("utf-8")' \
	  '    s.sendall(struct.pack("<I", len(data)) + data)' \
	  'def recvn(s, n):' \
	  '    b = bytearray()' \
	  '    while len(b) < n:' \
	  '        chunk = s.recv(n - len(b))' \
	  '        assert chunk, "unexpected EOF"' \
	  '        b.extend(chunk)' \
	  '    return bytes(b)' \
	  'def recv(s):' \
	  '    (n,) = struct.unpack("<I", recvn(s, 4))' \
	  '    return json.loads(recvn(s, n).decode("utf-8"))' \
	  'with tempfile.TemporaryDirectory(prefix="pgh-") as td:' \
	  '    sock_path = os.path.join(td, "s")' \
	  '    srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)' \
	  '    srv.bind(sock_path); srv.listen(1); srv.settimeout(5.0)' \
	  '    proc = subprocess.Popen([host_bin, "--socket", sock_path])' \
	  '    try:' \
	  '        conn, _ = srv.accept()' \
	  '        try:' \
	  '            send(conn, {"op": "load", "frame_id": 1, "path": ext, "libdir": libdir})' \
	  '            assert recv(conn)["op"] == "loaded"' \
	  '            send(conn, {"op": "call", "frame_id": 2, "library": ext, "symbol": "read_guc", "args": [], "fn_id": 1})' \
	  '            assert recv(conn)["value"] == "hello"' \
	  '            send(conn, {"op": "set_guc", "frame_id": 3, "name": "abi_v18.greeting", "value": "hi"})' \
	  '            assert recv(conn)["op"] == "value"' \
	  '            send(conn, {"op": "call", "frame_id": 4, "library": ext, "symbol": "arena_text_roundtrip", "args": ["pg18"], "fn_id": 2})' \
	  '            assert recv(conn)["value"] == "hi:pg18"' \
	  '            send(conn, {"op": "call", "frame_id": 5, "library": ext, "symbol": "try_catch_recover", "args": ["oops"], "fn_id": 3})' \
	  '            assert recv(conn)["value"] == "recovered:oops"' \
	  '            send(conn, {"op": "call", "frame_id": 6, "library": ext, "symbol": "alloc_overflow", "args": [], "fn_id": 4})' \
	  '            assert recv(conn)["value"] == "overflow_caught"' \
	  '            send(conn, {"op": "call", "frame_id": 7, "library": ext, "symbol": "rethrow_error", "args": ["inner"], "fn_id": 5})' \
	  '            r = recv(conn); assert r["op"] == "error" and r["sqlstate"] == "22000" and r["message"] == "rethrow:inner", r' \
	  '            send(conn, {"op": "call", "frame_id": 8, "library": ext, "symbol": "uncaught_error", "args": ["kaboom"], "fn_id": 6})' \
	  '            r = recv(conn); assert r["op"] == "error" and r["sqlstate"] == "22000" and r["message"] == "boom:kaboom" and r["detail"] == "detail text" and r["hint"] == "hint text", r' \
	  '            send(conn, {"op": "call", "frame_id": 9, "library": ext, "symbol": "arena_text_roundtrip", "args": ["still_alive"], "fn_id": 7})' \
	  '            assert recv(conn)["value"] == "hi:still_alive"' \
	  '            send(conn, {"op": "shutdown", "frame_id": 10})' \
	  '            assert recv(conn)["op"] == "value"' \
	  '        finally:' \
	  '            conn.close()' \
	  '    finally:' \
	  '        rc = proc.wait(timeout=5)' \
	  '        srv.close()' \
	  '        assert rc == 0, f"host exited with {rc}"' \
	| python3 - "$(ASAN_HOST_BIN)" "$(ASAN_BUILD_DIR)" "$(ASAN_BUILD_DIR)/abi_v18_ext$(DLSUFFIX)"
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

$(ASAN_BUILD_DIR)/abi_v18_ext$(DLSUFFIX): test_ext/abi_v18_ext.c pg18_abi.h | $(ASAN_BUILD_DIR)
	$(CC) $(CFLAGS) $(ASAN_FLAGS) -fPIC $(EXT_LDFLAGS) -o $@ test_ext/abi_v18_ext.c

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

$(BUILD_DIR)/abi_v18_ext$(DLSUFFIX): test_ext/abi_v18_ext.c pg18_abi.h | $(BUILD_DIR)
	$(CC) $(CFLAGS) -fPIC $(EXT_LDFLAGS) -o $@ test_ext/abi_v18_ext.c

clean:
	rm -rf $(BUILD_DIR) $(ASAN_BUILD_DIR)
