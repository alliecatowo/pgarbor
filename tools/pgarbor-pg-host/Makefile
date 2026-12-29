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
  $(BUILD_DIR)/abi_v18_ext$(DLSUFFIX) \
  $(BUILD_DIR)/failing_init_ext$(DLSUFFIX)

.PHONY: all test-asan clean

all: $(HOST_BIN) $(EXT_LIBS)

ASAN_BUILD_DIR ?= $(BUILD_DIR)-asan
ASAN_FLAGS := -fsanitize=address,undefined -fno-omit-frame-pointer -g
ASAN_HOST_BIN := $(ASAN_BUILD_DIR)/pgarbor-pg-host
ASAN_EXT_LIBS := \
  $(ASAN_BUILD_DIR)/sample_ext$(DLSUFFIX) \
  $(ASAN_BUILD_DIR)/bad_magic_ext$(DLSUFFIX) \
  $(ASAN_BUILD_DIR)/hook_ext$(DLSUFFIX) \
  $(ASAN_BUILD_DIR)/abi_v18_ext$(DLSUFFIX) \
  $(ASAN_BUILD_DIR)/failing_init_ext$(DLSUFFIX)

test-asan: $(ASAN_HOST_BIN) $(ASAN_EXT_LIBS)
	@echo "Built ASan/UBSan C11 host and test extensions in $(ASAN_BUILD_DIR)"
	@if $(ASAN_HOST_BIN) 2>/dev/null; then \
		echo "ERROR: expected non-zero exit without --socket" >&2; exit 1; \
	fi
	@printf '%s\n' \
	  'import json, os, socket, struct, subprocess, sys, tempfile' \
	  'host_bin, libdir, ext, fail_ext, sample_ext = sys.argv[1], sys.argv[2], sys.argv[3], sys.argv[4], sys.argv[5]' \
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
	  '            send(conn, {"op": "call", "frame_id": 10, "library": ext, "symbol": "cache_greeting_ptr", "args": [], "fn_id": 8})' \
	  '            assert recv(conn)["value"] == "hi"' \
	  '            send(conn, {"op": "load", "frame_id": 11, "path": fail_ext, "libdir": libdir})' \
	  '            r = recv(conn); assert r["op"] == "error" and r["sqlstate"] == "XX000" and "init failed intentionally" in r["message"], r' \
	  '            send(conn, {"op": "load", "frame_id": 12, "path": sample_ext, "libdir": libdir})' \
	  '            r = recv(conn); assert r["op"] == "loaded", r' \
	  '            assert all(v == 0 for v in r["hooks"]["hooks"].values()), r' \
	  '            assert r["hooks"]["bgworkers"] == [], r' \
	  '            assert r["hooks"]["shmem_bytes"] == 0, r' \
	  '            send(conn, {"op": "call", "frame_id": 13, "library": ext, "symbol": "read_guc", "args": [], "fn_id": 9})' \
	  '            assert recv(conn)["value"] == "hi"' \
	  '            send(conn, {"op": "set_guc", "frame_id": 14, "name": "abi_v18.greeting", "value": "after_rb"})' \
	  '            assert recv(conn)["op"] == "value"' \
	  '            send(conn, {"op": "call", "frame_id": 15, "library": ext, "symbol": "read_cached_greeting_ptr", "args": [], "fn_id": 10})' \
	  '            assert recv(conn)["value"] == "hi"' \
	  '            send(conn, {"op": "set_guc", "frame_id": 16, "name": "abi_v18.suset_var", "value": "nope"})' \
	  '            r = recv(conn); assert r["op"] == "error" and r["sqlstate"] == "42501", r' \
	  '            send(conn, {"op": "set_guc", "frame_id": 17, "name": "abi_v18.suset_var", "value": "su_val", "is_superuser": True})' \
	  '            assert recv(conn)["op"] == "value"' \
	  '            send(conn, {"op": "call", "frame_id": 18, "library": ext, "symbol": "read_suset_guc", "args": [], "fn_id": 11})' \
	  '            assert recv(conn)["value"] == "su_val"' \
	  '            send(conn, {"op": "set_guc", "frame_id": 19, "name": "abi_v18.checked_var", "value": "assign_throw"})' \
	  '            r = recv(conn); assert r["op"] == "error" and r["sqlstate"] == "XX000", r' \
	  '            send(conn, {"op": "call", "frame_id": 20, "library": ext, "symbol": "read_last_assigned", "args": [], "fn_id": 12})' \
	  '            assert recv(conn)["value"] == "assign_throw"' \
	  '            send(conn, {"op": "call", "frame_id": 21, "library": ext, "symbol": "six_caught_errors", "args": [], "fn_id": 13})' \
	  '            assert recv(conn)["value"] == "six_ok"' \
	  '            send(conn, {"op": "call", "frame_id": 22, "library": ext, "symbol": "return_oversized_text", "args": [], "fn_id": 14})' \
	  '            r = recv(conn); assert r["op"] == "error" and r["sqlstate"] == "54000", r' \
	  '            send(conn, {"op": "call", "frame_id": 23, "library": ext, "symbol": "return_oversized_escaped_text", "args": [], "fn_id": 15})' \
	  '            r = recv(conn); assert r["op"] == "error" and r["sqlstate"] == "54000", r' \
	  '            send(conn, {"op": "call", "frame_id": 24, "library": ext, "symbol": "return_oversized_cstring", "args": [], "fn_id": 16})' \
	  '            r = recv(conn); assert r["op"] == "error" and r["sqlstate"] == "54000", r' \
	  '            send(conn, {"op": "call", "frame_id": 25, "library": ext, "symbol": "return_invalid_utf8_cstring", "args": [], "fn_id": 17})' \
	  '            r = recv(conn); assert r["op"] == "error" and r["sqlstate"] == "22021", r' \
	  '            send(conn, {"op": "call", "frame_id": 26, "library": ext, "symbol": "read_guc", "args": [], "fn_id": 18})' \
	  '            assert recv(conn)["value"] == "after_rb"' \
	  '            send(conn, {"op": "set_guc", "frame_id": 27, "name": "abi_v18.no_such_guc", "value": "x"})' \
	  '            r = recv(conn); assert r["op"] == "error" and r["sqlstate"] == "42704", r' \
	  '            send(conn, {"op": "set_guc", "frame_id": 28, "name": "abi_v18.realloc_trigger", "value": "trigger_check"})' \
	  '            assert recv(conn)["op"] == "value"' \
	  '            send(conn, {"op": "call", "frame_id": 29, "library": ext, "symbol": "read_realloc_trigger", "args": [], "fn_id": 19})' \
	  '            assert recv(conn)["value"] == "trigger_check"' \
	  '            send(conn, {"op": "set_guc", "frame_id": 30, "name": "abi_v18.realloc_trigger", "value": "trigger_assign"})' \
	  '            assert recv(conn)["op"] == "value"' \
	  '            send(conn, {"op": "call", "frame_id": 31, "library": ext, "symbol": "read_realloc_trigger", "args": [], "fn_id": 20})' \
	  '            assert recv(conn)["value"] == "trigger_assign"' \
	  '            send(conn, {"op": "set_guc", "frame_id": 32, "name": "abi_v18.dyn_c_31", "value": "ok_c"})' \
	  '            assert recv(conn)["op"] == "value"' \
	  '            send(conn, {"op": "set_guc", "frame_id": 33, "name": "abi_v18.dyn_a_31", "value": "ok_a"})' \
	  '            assert recv(conn)["op"] == "value"' \
	  '            send(conn, {"op": "shutdown", "frame_id": 34})' \
	  '            assert recv(conn)["op"] == "value"' \
	  '        finally:' \
	  '            conn.close()' \
	  '    finally:' \
	  '        rc = proc.wait(timeout=5)' \
	  '        srv.close()' \
	  '        assert rc == 0, f"host exited with {rc}"' \
	| python3 - "$(ASAN_HOST_BIN)" "$(ASAN_BUILD_DIR)" "$(ASAN_BUILD_DIR)/abi_v18_ext$(DLSUFFIX)" "$(ASAN_BUILD_DIR)/failing_init_ext$(DLSUFFIX)" "$(ASAN_BUILD_DIR)/sample_ext$(DLSUFFIX)"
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

$(ASAN_BUILD_DIR)/failing_init_ext$(DLSUFFIX): test_ext/failing_init_ext.c pg18_abi.h | $(ASAN_BUILD_DIR)
	$(CC) $(CFLAGS) $(ASAN_FLAGS) -fPIC $(EXT_LDFLAGS) -o $@ test_ext/failing_init_ext.c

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

$(BUILD_DIR)/failing_init_ext$(DLSUFFIX): test_ext/failing_init_ext.c pg18_abi.h | $(BUILD_DIR)
	$(CC) $(CFLAGS) -fPIC $(EXT_LDFLAGS) -o $@ test_ext/failing_init_ext.c

clean:
	rm -rf $(BUILD_DIR) $(ASAN_BUILD_DIR)
