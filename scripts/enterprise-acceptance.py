#!/usr/bin/env python3
"""External fresh-deployment smoke through two Gateways and the normal management CLI.

Does not provision SQL, mint grants, start services, inject observations, or certify
all enterprise fault/capacity gates. Run only after the production deployment steps.
"""
import argparse
import hashlib
import http.client as http_client
import json
import os
from pathlib import Path
import secrets
import ssl
import subprocess
import sys
import time
from urllib.parse import urlsplit

LIMIT = 8 * 1024 * 1024


class Rejected(Exception):
    """Closed operational failure; never include request bodies or credentials."""


def require(condition, code):
    if not condition:
        raise Rejected(code)


def unique_object(pairs):
    result = {}
    for key, value in pairs:
        require(key not in result, "duplicate_json_key")
        result[key] = value
    return result


def read_json(path):
    raw = Path(path).read_bytes()
    require(len(raw) <= LIMIT, "input_too_large")
    return json.loads(raw, object_pairs_hook=unique_object)


def sha(raw):
    return hashlib.sha256(raw).hexdigest()


def save(root, name, value):
    raw = json.dumps(value, indent=2, ensure_ascii=False).encode() + b"\n"
    with (root / name).open("xb") as stream:
        stream.write(raw)


def one(rows, code):
    require(isinstance(rows, list) and len(rows) == 1, code)
    return rows[0]


def command(cfg, argv, payload=None):
    # No shell, no arbitrary fixture command, and no token on argv.
    env = {**os.environ, "HIROUTE_RUNTIME_DIR": cfg["management_runtime"]}
    try:
        result = subprocess.run(
            [cfg["cli"], *argv, "--output", "json"],
            input=None if payload is None else json.dumps(payload).encode(),
            stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            timeout=cfg["query_timeout_seconds"], env=env, check=False,
        )
    except (OSError, subprocess.TimeoutExpired):
        raise Rejected("management_command_unavailable") from None
    require(result.returncode == 0, "management_command_failed")
    require(len(result.stdout) <= LIMIT, "management_response_too_large")
    envelope = json.loads(result.stdout, object_pairs_hook=unique_object)
    capture = cfg.get("_capture_root")
    if capture is not None:
        number = cfg["_capture_number"]
        cfg["_capture_number"] += 1
        save(capture, f"query-{number:05d}.json", {
            "argv": argv, "request": payload, "stdout_sha256": sha(result.stdout),
            "response": envelope})
    require(envelope.get("status") == "succeeded", "management_envelope_failed")
    require("data" in envelope, "management_data_missing")
    return envelope["data"]


def query(cfg, family, view, value):
    return command(cfg, [*family, "--request-stdin"], {
        "schema": "hiroute.observation.query/v2",
        "intent": {"view": view, "query": value},
    })


def connection(gateway, timeout):
    url = urlsplit(gateway["origin"])
    require(url.scheme in ("http", "https") and url.hostname
            and not url.username and not url.password and not url.query
            and not url.fragment and url.path in ("", "/"), "gateway_origin_invalid")
    if url.scheme == "http":
        require(url.hostname in ("127.0.0.1", "::1", "localhost")
                or gateway.get("allow_plaintext_http") is True, "plaintext_gateway_not_explicit")
        return http_client.HTTPConnection(url.hostname, url.port, timeout=timeout)
    context = ssl.create_default_context(cafile=gateway.get("ca_file"))
    return http_client.HTTPSConnection(url.hostname, url.port, timeout=timeout, context=context)


def http(gateway, timeout, method, path, body=None, token=None, session=None):
    client = connection(gateway, timeout)
    headers = {"Content-Type": "application/json"}
    if token is not None:
        headers["X-HiRoute-Token"] = token
    if session is not None:
        headers["session-id"] = session
    started = time.time_ns()
    try:
        client.request(method, path, body=None if body is None else json.dumps(body).encode(), headers=headers)
        response = client.getresponse()
        wire = response.read(LIMIT + 1)
        require(len(wire) <= LIMIT, "gateway_response_too_large")
        value = json.loads(wire, object_pairs_hook=unique_object)
        return response.status, value, {
            "started_ns": started, "completed_ns": time.time_ns(),
            "status": response.status, "response_sha256": sha(wire),
            "gateway_x_request_id": response.getheader("x-request-id"),
        }
    finally:
        client.close()


def pages(cfg, family, view, request, field):
    result = []
    seen = set()
    for _ in range(100):
        page = query(cfg, family, view, request)
        result.extend(page[field])
        cursor = page.get("next_cursor")
        if cursor is None:
            return result
        require(cursor not in seen, "query_cursor_repeated")
        seen.add(cursor)
        request = {**request, "cursor": cursor}
    raise Rejected("query_page_limit")


def price(cfg):
    response = command(cfg, ["prices", "effective", "--request-stdin"], {
        "targets": [{"query_id": "fresh-deployment", "target_locator": {
            "kind": "binding", "binding_id": cfg["binding_id"]},
            "currency": cfg["currency"], "valuation_kind": "usage_estimate"}],
    })
    require(response.get("pending_activation") is False, "price_activation_pending")
    quote = one(response["items"], "price_target_ambiguous")["quote"]
    require(quote["currency"] == cfg["currency"]
            and quote["unit"] == "micros_per_million_tokens", "price_unit_invalid")
    require(quote["exact_target"]["workspace_id"] == cfg["workspace"], "price_workspace_mismatch")
    return response


def amount(quote, usage):
    # This bounded smoke selects ordinary inclusive-input, exclusive-cache Native
    # Responses usage. Unknown buckets never become zero or a claimed paid amount.
    counts = {key: usage.get(key + "_tokens") for key in ("input", "output", "cache_read", "cache_write")}
    require(all(type(value) is int and value >= 0 for value in counts.values()), "usage_bucket_unknown")
    uncached = counts["input"] - counts["cache_read"] - counts["cache_write"]
    require(uncached >= 0, "cache_buckets_exceed_input")
    counts = {"input_uncached": uncached, "output": counts["output"],
              "cache_read": counts["cache_read"], "cache_write": counts["cache_write"]}
    total = 0
    for key, count in counts.items():
        rate = quote["rates"][key]
        if count == 0 and rate["state"] == "unknown":
            continue
        require(rate["state"] == "known" and type(rate["micros_per_million_tokens"]) is int
                and rate["micros_per_million_tokens"] >= 0, "price_bucket_unknown")
        total += count * rate["micros_per_million_tokens"]
    return (total + 500000) // 1000000


def observe(cfg, gateway, start_ms, end_ms, excluded):
    deadline = time.monotonic() + cfg["settlement_timeout_seconds"]
    expected = gateway["execution_producer"]
    while True:
        window = {"from_ms": start_ms - cfg["clock_skew_ms"], "to_ms": end_ms + cfg["clock_skew_ms"],
                  "session_id": None, "request_id": None, "limit": 100, "cursor": None}
        sessions = pages(cfg, ["sessions", "list"], "sessions", window, "sessions")
        candidates = []
        for session in sessions:
            rows = pages(cfg, ["sessions", "show"], "timeline", {
                **window, "session_id": session["session_id"]}, "requests")
            for row in rows:
                if (row["request_id"] in excluded or row.get("outcome") != "accepted"
                        or row.get("routing_context", {}).get("plan_id") != cfg["plan_id"]
                        or row.get("final_native_model") != cfg["native_model"]):
                    continue
                receipt = command(cfg, ["sessions", "receipt", row["receipt_id"]])
                if receipt["producer"]["stream"] == expected:
                    candidates.append((row, receipt))
        require(len(candidates) <= 1, "request_producer_window_ambiguous")
        if (candidates and candidates[0][1].get("outcome") == "accepted"
                and candidates[0][1].get("facts_completeness") == "complete"):
            return candidates[0]
        require(time.monotonic() < deadline, "request_not_persisted")
        time.sleep(0.25)


def inspect(cfg, gateway, foreground, document, row, receipt, quote):
    require(receipt["request_id"] == row["request_id"] and receipt["workspace_id"] == cfg["workspace"], "receipt_identity_mismatch")
    trust = receipt["trust"]
    require(trust["agent_plan_id"] == cfg["plan_id"] and trust["served_model_id"] == cfg["model_alias"]
            and trust["grant_id"] == cfg["grant_id"] and trust["grant_generation"] == cfg["grant_generation"], "request_plan_mismatch")
    require(str(trust["gateway_publication_revision"]) == str(gateway["ready"]["publication_revision"])
            and trust["gateway_publication_digest"] == gateway["ready"]["publication_digest"], "request_publication_mismatch")
    facts = receipt["ordered_facts"]
    started = one([f for f in facts if f["fact"]["kind"] == "attempt_started"], "attempt_not_single")
    finished = one([f for f in facts if f["fact"]["kind"] == "attempt_finished"], "completion_not_single")
    used = one([f for f in facts if f["fact"]["kind"] == "usage_and_cache"
                and f["fact"]["source"] == "provider_completion"], "usage_not_single")
    require(started["attempt_id"] == finished["attempt_id"] == used["attempt_id"] == receipt["final_attempt_id"], "attempt_identity_mismatch")
    require(row["final_native_model"] == cfg["native_model"], "timeline_model_mismatch")
    require(receipt["facts_completeness"] == "complete", "receipt_facts_incomplete")
    require(started["fact"]["stable_binding_id"] == cfg["binding_id"]
            and started["fact"]["request_model"] == cfg["native_model"], "native_binding_mismatch")
    require(finished["fact"]["outcome"] == "accepted" and finished["fact"]["provider_http_status"] == 200, "attempt_not_accepted")
    provider_id = finished["fact"].get("provider_request_id")
    # A provider HTTP request ID and a Responses body ID are different locators.
    # Retain both; this smoke binds by the exact registered producer/window.
    for bucket in ("input", "output"):
        require(document["usage"][bucket + "_tokens"] == used["fact"][bucket + "_tokens"], "foreground_usage_mismatch")
    safe = pages(cfg, ["sessions", "receipt"], "facts", {
        "request_id": row["request_id"], "limit": 1, "cursor": None,
        "include_routing_observations": False}, "facts")
    identities = {(f["event_id"], f["sequence"]) for f in safe}
    require(len(identities) == len(safe) and identities == {(f["event_id"], f["sequence"]) for f in facts}, "fact_pagination_incomplete")
    expected_amount = amount(quote, used["fact"])
    value_request = {
        "from_ms": foreground["started_ns"] // 1000000 - cfg["clock_skew_ms"],
        "to_ms": time.time_ns() // 1000000 + cfg["clock_skew_ms"],
        "agent_plan_id": cfg["plan_id"], "period": None, "group_by": "none",
        "currency": cfg["currency"], "session_id": row["session_id"],
    }
    deadline = time.monotonic() + cfg["settlement_timeout_seconds"]
    while True:
        value = query(cfg, ["value", "show"], "value_report", value_request)
        amounts = value["summary"]["amounts"]
        if len(amounts) == 1:
            billed = amounts[0]
            if (billed["currency"] == cfg["currency"] and billed["coverage"] == "complete"
                    and billed["known_sum_micros"] == expected_amount):
                break
        require(time.monotonic() < deadline, "persisted_value_mismatch_or_unknown")
        time.sleep(0.25)
    return {"request_id": row["request_id"], "receipt_id": receipt["receipt_id"],
            "attempt_id": receipt["final_attempt_id"], "facts": len(safe),
            "currency": cfg["currency"], "known_sum_micros": expected_amount,
            "provider_id_exposed_in_receipt": provider_id is not None}, safe, value


def run(cfg, root, result):
    cfg["_capture_root"] = root
    cfg["_capture_number"] = 0
    require(cfg["schema"] == "hiroute.enterprise-acceptance-input/v1", "config_schema")
    require(len(cfg["gateways"]) == 2, "two_gateways_required")
    require(len({g["origin"] for g in cfg["gateways"]}) == 2, "gateway_origins_not_distinct")
    require(len({g["execution_producer"]["producer_epoch"] for g in cfg["gateways"]}) == 2, "producer_epochs_not_distinct")
    require(len(cfg["source_sha"]) == 40 and all(c in "0123456789abcdef" for c in cfg["source_sha"]), "source_sha_invalid")
    for key in ("query_timeout_seconds", "settlement_timeout_seconds", "request_timeout_seconds"):
        require(type(cfg[key]) in (int, float) and 0 < cfg[key] <= 600, "timeout_invalid")
    require(type(cfg["max_output_tokens"]) is int and 0 < cfg["max_output_tokens"] <= 32768, "max_output_tokens_invalid")
    require(type(cfg["clock_skew_ms"]) is int and 0 <= cfg["clock_skew_ms"] <= 60000, "clock_skew_invalid")
    token = Path(cfg["employee_token_file"]).read_text().rstrip("\r\n")
    require(token and not any(c.isspace() for c in token), "employee_token_invalid")
    existing = query(cfg, ["sessions", "list"], "sessions", {
        "from_ms": 0, "to_ms": time.time_ns() // 1000000 + cfg["clock_skew_ms"],
        "session_id": None, "request_id": None, "limit": 1, "cursor": None})
    require(existing["sessions"] == [] and existing.get("next_cursor") is None, "fresh_workspace_has_prior_requests")
    published = command(cfg, ["routing", "show", cfg["plan_id"]])
    require(str(published["publication"]["revision"]) == str(cfg["publication_revision"])
            and published["publication"]["digest"] == cfg["publication_record_digest"], "active_record_mismatch")
    save(root, "publication-before.json", published)
    prices = price(cfg)
    quote = prices["items"][0]["quote"]
    save(root, "price-before.json", prices)
    seen = set()
    for index, original in enumerate(cfg["gateways"]):
        gateway = dict(original)
        status, ready, _ = http(gateway, cfg["query_timeout_seconds"], "GET", "/_hiroute/ready")
        require(status == 200 and ready.get("schema_version") == "hiroute.gateway.ready/v2"
                and ready.get("status") == "ready", "gateway_not_ready")
        gateway["ready"] = ready
        save(root, f"gateway-{index}-ready.json", ready)
        require(str(ready["publication_revision"]) == str(cfg["publication_revision"])
                and ready["publication_digest"] == cfg["gateway_payload_digest"], "gateway_publication_not_expected")
        status, models, _ = http(gateway, cfg["query_timeout_seconds"], "GET", "/v1/models", token=token)
        require(status == 200 and any(model.get("id") == cfg["model_alias"]
                for model in models.get("data", [])), "employee_model_not_authorized")
        save(root, f"gateway-{index}-models.json", models)
        # A wrong employee credential must be rejected before the paid request.
        status, _, rejected = http(gateway, cfg["query_timeout_seconds"], "POST", "/v1/responses",
            {"model": cfg["model_alias"], "input": "unauthorized acceptance probe", "stream": False},
            token=secrets.token_urlsafe(32))
        save(root, f"gateway-{index}-unauthorized.json", rejected)
        require(status == 401, "wrong_employee_token_not_rejected")
        attempt = {"gateway_index": index, "started_at_ns": time.time_ns(), "outcome": "unknown"}
        result["model_request_attempts"].append(attempt)
        status, response, foreground = http(gateway, cfg["request_timeout_seconds"], "POST", "/v1/responses",
            {"model": cfg["model_alias"], "input": "Fresh deployment acceptance " + secrets.token_hex(16),
             "stream": False, "max_output_tokens": cfg["max_output_tokens"]},
            token=token, session="fresh-acceptance-" + secrets.token_hex(16))
        attempt.update(http_status=status, completed_at_ns=foreground["completed_ns"])
        save(root, f"gateway-{index}-foreground.json", {**foreground,
            "response_id": response.get("id"), "usage": response.get("usage")})
        require(status == 200 and isinstance(response.get("id"), str) and response["id"], "model_request_failed")
        require(response.get("usage") is not None, "provider_usage_missing")
        require(response.get("status") == "completed" and any(
            part.get("text") for item in response.get("output", [])
            for part in item.get("content", []) if isinstance(part, dict)), "model_output_incomplete")
        row, receipt = observe(cfg, gateway, foreground["started_ns"] // 1000000, foreground["completed_ns"] // 1000000, seen)
        save(root, f"gateway-{index}-receipt.json", receipt)
        proof, facts, value = inspect(cfg, gateway, foreground, response, row, receipt, quote)
        save(root, f"gateway-{index}-facts.json", facts)
        save(root, f"gateway-{index}-value.json", value)
        seen.add(proof["request_id"])
        result["requests"].append({"gateway_index": index, **proof})
        attempt["outcome"] = "accepted_and_persisted"
    after = price(cfg)
    save(root, "price-after.json", after)
    before_quote = {key: value for key, value in quote.items() if key not in ("attempt_execution_at", "quote_digest")}
    after_quote = {key: value for key, value in after["items"][0]["quote"].items() if key not in ("attempt_execution_at", "quote_digest")}
    require(after["generation_ref"] == prices["generation_ref"] and after_quote == before_quote, "price_changed_during_acceptance")
    published_after = command(cfg, ["routing", "show", cfg["plan_id"]])
    save(root, "publication-after.json", published_after)
    require(published_after["publication"] == published["publication"], "publication_changed_during_acceptance")
    result.update(verdict="fresh_deployment_smoke_passed", source_sha=cfg["source_sha"],
                  source_binding="Operator-supplied deployment source; no remote binary attestation is fabricated",
                  limitations=["This smoke does not certify all 43 acceptance tasks or fault/capacity gates",
                    "Normal management query proves persisted projection, not direct PG wire-byte equality",
                    "Effective quote is checked before/after; it is not claimed as a receipt DTO field",
                    "Provider HTTP request IDs and response body IDs are distinct; the exact registered producer/window binds this query",
                    "HTTP401 alone is not an independent supplier zero-call ledger",
                    "No real Kubernetes, PVC takeover, commercial bill, Higress, Desktop or legacy/import qualification"])


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--config", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True, help="new private evidence directory")
    args = parser.parse_args()
    os.umask(0o077)
    args.output.mkdir(mode=0o700, parents=True, exist_ok=False)
    result = {"schema": "hiroute.enterprise-acceptance/v1", "verdict": "failed", "requests": [], "model_request_attempts": []}
    exit_code = 1
    try:
        cfg = read_json(args.config)
        require(isinstance(cfg, dict), "config_object_required")
        result["source_sha"] = cfg.get("source_sha")
        result["input_sha256"] = sha(args.config.read_bytes())
        run(cfg, args.output, result)
        exit_code = 0
    except (Rejected, KeyError, IndexError, AttributeError, TypeError, ValueError, OSError,
            subprocess.SubprocessError, http_client.HTTPException) as error:
        result["error"] = str(error) if isinstance(error, Rejected) else "invalid_or_unavailable_input"
    finally:
        result["completed_at_ns"] = time.time_ns()
        save(args.output, "result.json", result)
        manifest = {p.name: {"sha256": sha(p.read_bytes()), "bytes": p.stat().st_size}
                    for p in sorted(args.output.iterdir()) if p.is_file()}
        save(args.output, "manifest.json", manifest)
    print(json.dumps({"verdict": result["verdict"], "error": result.get("error")}))
    return exit_code


if __name__ == "__main__":
    sys.exit(main())
