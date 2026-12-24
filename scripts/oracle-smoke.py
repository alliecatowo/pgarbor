"""Verify the pinned server in a disposable loopback-only fixture."""
import socket
import sys
import uuid
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "harness"))
from pgarbor_harness.oracle.container import ContainerSpec, OracleContainer, runtime
from pgarbor_harness import config

name = "pgarbor-check-" + uuid.uuid4().hex[:12]
with socket.socket() as sock:
    sock.bind(("127.0.0.1", 0))
    port = sock.getsockname()[1]
oracle = OracleContainer(ContainerSpec(name=name, data_volume=name, host_port=port))
print(runtime(), name, config.PG_IMAGE, flush=True)
try:
    oracle.ensure()
    state = oracle.status()
    if not state.running or oracle.drift(state):
        raise RuntimeError(str(state))
    result = oracle.exec_psql("SELECT current_setting('server_version_num'), 6 * 7;").strip()
    print(result)
    if result != "180007|42":
        raise RuntimeError("wrong PostgreSQL version or result")
    if "--simulate-failure" in sys.argv:
        raise RuntimeError("simulated post-start failure")
finally:
    oracle.remove(keep_volume=False)
    if oracle.status().exists:
        raise RuntimeError("cleanup failed")
    print("cleaned", name)
