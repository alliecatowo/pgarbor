"""Exercise OTLP/HTTP with a loopback receiver, never a configured provider."""

import tempfile
import unittest
from http.server import BaseHTTPRequestHandler, HTTPServer
from threading import Thread
from unittest.mock import patch

from opentelemetry.exporter.otlp.proto.http.trace_exporter import OTLPSpanExporter
from opentelemetry.proto.collector.trace.v1.trace_service_pb2 import (
    ExportTraceServiceRequest,
)
from opentelemetry.sdk.resources import Resource
from opentelemetry.sdk.trace import TracerProvider
from opentelemetry.sdk.trace.export import SimpleSpanProcessor

from web import app_for


class SignalTest(unittest.TestCase):
    def test_export(self):
        messages = []

        class Receiver(BaseHTTPRequestHandler):
            def do_POST(self):
                messages.append(self.rfile.read(int(self.headers["content-length"])))
                self.send_response(200)
                self.end_headers()

        with (
            HTTPServer(("127.0.0.1", 0), Receiver) as server,
            tempfile.TemporaryDirectory() as root,
            patch.dict("os.environ", {}, clear=True),
        ):
            thread = Thread(target=server.serve_forever, daemon=True)
            thread.start()
            provider = TracerProvider(
                resource=Resource({"service.name": "control-test"})
            )
            exporter = OTLPSpanExporter(
                endpoint=f"http://127.0.0.1:{server.server_port}/v1/traces"
            )
            provider.add_span_processor(SimpleSpanProcessor(exporter))
            try:
                with patch(
                    "web.trace.get_tracer",
                    return_value=provider.get_tracer("pgarbor.control"),
                ):
                    app = app_for(root, local=True)
                app.config.update(TESTING=True, WTF_CSRF_ENABLED=False)
                c = app.test_client()
                url = c.post("/teams", data={"name": "private-tenant-name"}).location
                with (
                    patch.dict("os.environ", {"SENTRY_DSN": "mock"}),
                    patch("sentry_sdk.capture_message") as capture,
                ):
                    c.post(
                        url + "/preview",
                        data={
                            "project": "private-project",
                            "revision": "invalid",
                            "refs": "private-ref",
                        },
                    )
                    capture.assert_called_once_with(
                        "PGArbor action failed: preview", level="error"
                    )
                self.assertEqual(len(messages), 1)
                self.assertNotIn(b"private-", messages[0])
                data = ExportTraceServiceRequest.FromString(messages[0])
                span = data.resource_spans[0].scope_spans[0].spans[0]
                self.assertEqual(span.name, "pgarbor.preview")
                self.assertEqual(span.status.code, 2)
            finally:
                provider.shutdown()
                server.shutdown()
                thread.join()
