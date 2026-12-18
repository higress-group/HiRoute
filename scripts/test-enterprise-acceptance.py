#!/usr/bin/env python3
"""Prepared offline regressions; never start a service or make a model request."""
from contextlib import redirect_stdout
import http.client as http_client
import importlib.util
import io
import json
from pathlib import Path
import ssl
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import Mock, patch

spec = importlib.util.spec_from_file_location(
    "enterprise_acceptance", Path(__file__).with_name("enterprise-acceptance.py"))
acceptance = importlib.util.module_from_spec(spec)
spec.loader.exec_module(acceptance)


class AccountingTests(unittest.TestCase):
    def quote(self):
        return {"rates": {key: {"state": "known", "micros_per_million_tokens": value}
                          for key, value in {"input_uncached": 1000000, "output": 2000000,
                                             "cache_read": 100000, "cache_write": 1500000}.items()}}

    def usage(self):
        return {"input_tokens": 3, "output_tokens": 2,
                "cache_read_tokens": 0, "cache_write_tokens": 0}

    def test_actual_three_input_two_output_cost_seven_micros(self):
        self.assertEqual(acceptance.amount(self.quote(), self.usage()), 7)

    def test_unknown_token_bucket_cannot_be_zero_filled(self):
        usage = self.usage()
        usage["cache_write_tokens"] = None
        with self.assertRaisesRegex(acceptance.Rejected, "usage_bucket_unknown"):
            acceptance.amount(self.quote(), usage)

    def test_boolean_is_not_a_token_count(self):
        usage = self.usage()
        usage["input_tokens"] = True
        with self.assertRaisesRegex(acceptance.Rejected, "usage_bucket_unknown"):
            acceptance.amount(self.quote(), usage)

    def test_exclusive_cache_cannot_exceed_inclusive_input(self):
        usage = self.usage()
        usage["cache_read_tokens"] = 4
        with self.assertRaisesRegex(acceptance.Rejected, "cache_buckets_exceed_input"):
            acceptance.amount(self.quote(), usage)

    def test_unknown_nonzero_rate_cannot_be_a_paid_amount(self):
        quote = self.quote()
        quote["rates"]["output"] = {"state": "unknown"}
        with self.assertRaisesRegex(acceptance.Rejected, "price_bucket_unknown"):
            acceptance.amount(quote, self.usage())


class QueryTests(unittest.TestCase):
    def test_nonloopback_plaintext_requires_an_explicit_deployment_choice(self):
        with self.assertRaisesRegex(acceptance.Rejected, "plaintext_gateway_not_explicit"):
            acceptance.connection({"origin": "http://gateway.example.invalid:8080"}, 5)

    def test_duplicate_json_keys_do_not_change_the_accepted_identity(self):
        with self.assertRaisesRegex(acceptance.Rejected, "duplicate_json_key"):
            json.loads('{"source_sha":"first","source_sha":"second"}',
                       object_pairs_hook=acceptance.unique_object)

    def test_repeated_cursor_cannot_claim_complete_fact_coverage(self):
        with patch.object(acceptance, "query", return_value={"facts": [], "next_cursor": "same"}):
            with self.assertRaisesRegex(acceptance.Rejected, "query_cursor_repeated"):
                acceptance.pages({}, ["sessions", "receipt"], "facts", {}, "facts")

    def test_real_machine_envelope_uses_status_succeeded(self):
        config = {"cli": "/not-launched/hiroute", "management_runtime": "/private/runtime",
                  "query_timeout_seconds": 5}
        result = SimpleNamespace(returncode=0, stdout=b'{"status":"succeeded","data":{"actual":1}}')
        with patch.object(acceptance.subprocess, "run", return_value=result):
            self.assertEqual(acceptance.command(config, ["sessions", "status"]), {"actual": 1})

    def test_cli_nonzero_exit_is_not_a_successful_query(self):
        config = {"cli": "/not-launched/hiroute", "management_runtime": "/private/runtime",
                  "query_timeout_seconds": 5}
        result = SimpleNamespace(returncode=1, stdout=b'{"status":"succeeded","data":{}}')
        with patch.object(acceptance.subprocess, "run", return_value=result):
            with self.assertRaisesRegex(acceptance.Rejected, "management_command_failed"):
                acceptance.command(config, ["sessions", "status"])


class TransportTests(unittest.TestCase):
    def test_real_loopback_http_connection_is_constructed_without_connecting(self):
        client = acceptance.connection({"origin": "http://127.0.0.1:8123"}, 5)
        try:
            self.assertIsInstance(client, http_client.HTTPConnection)
            self.assertEqual((client.host, client.port, client.timeout), ("127.0.0.1", 8123, 5))
            self.assertIsNone(client.sock)
        finally:
            client.close()

    def test_real_https_connection_uses_configured_context_without_connecting(self):
        context = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
        with patch.object(acceptance.ssl, "create_default_context", return_value=context) as create:
            client = acceptance.connection({"origin": "https://gateway.example:8443",
                                            "ca_file": "/not-read/ca.pem"}, 7)
        try:
            create.assert_called_once_with(cafile="/not-read/ca.pem")
            self.assertIsInstance(client, http_client.HTTPSConnection)
            self.assertEqual((client.host, client.port, client.timeout), ("gateway.example", 8443, 7))
            self.assertIs(client._context, context)
            self.assertIsNone(client.sock)
        finally:
            client.close()

    def test_http_exception_closes_client_and_main_writes_a_closed_failure(self):
        client = Mock()
        client.request.side_effect = http_client.HTTPException("private transport diagnostic")

        def request(_config, _root, _result):
            acceptance.http({"origin": "http://127.0.0.1:8123"}, 5, "GET", "/_hiroute/ready")

        original_umask = acceptance.os.umask(0o077)
        try:
            with tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                config = root / "input.json"
                config.write_text(json.dumps({"source_sha": "a" * 40}))
                output = root / "evidence"
                stdout = io.StringIO()
                with patch.object(acceptance.sys, "argv", ["enterprise-acceptance.py", "--config",
                                  str(config), "--output", str(output)]), \
                     patch.object(acceptance, "run", side_effect=request), \
                     patch.object(acceptance, "connection", return_value=client), \
                     redirect_stdout(stdout):
                    self.assertEqual(acceptance.main(), 1)
                result = json.loads((output / "result.json").read_text())
                self.assertEqual(result["verdict"], "failed")
                self.assertEqual(result["error"], "invalid_or_unavailable_input")
                self.assertEqual(result["requests"], [])
                self.assertEqual(result["model_request_attempts"], [])
                self.assertEqual(json.loads(stdout.getvalue()), {
                    "verdict": "failed", "error": "invalid_or_unavailable_input"})
                self.assertNotIn("private transport diagnostic", (output / "result.json").read_text())
                self.assertIn("result.json", json.loads((output / "manifest.json").read_text()))
        finally:
            acceptance.os.umask(original_umask)
        client.request.assert_called_once()
        client.close.assert_called_once_with()


if __name__ == "__main__":
    unittest.main()
