#!/usr/bin/env python3
"""Offline conformance gate for shipped and staged Flaggo contracts."""
from __future__ import annotations

import base64
import binascii
import gzip
import hashlib
import json
import re
import sys
import zlib
from copy import deepcopy
from decimal import Decimal
from pathlib import Path

import rfc8785
from jsonschema import Draft202012Validator, FormatChecker
from openapi_spec_validator import validate_spec
from referencing import Registry, Resource
from referencing.jsonschema import DRAFT202012

CONTRACTS = Path(__file__).resolve().parents[1]
SCHEMAS_DIR = CONTRACTS / "schemas"
OPENAPI_DIR = CONTRACTS / "openapi"
FIXTURES_DIR = CONTRACTS / "fixtures"
OTEL_DIR = CONTRACTS / "otel"
MANIFEST = CONTRACTS / "conformance" / "fixture-manifest-v1.json"
OTLP_PROFILE = OTEL_DIR / "flaggo-otlp-http-profile-v2.json"
SERVICE_OBSERVABILITY_PROFILE = (
    OTEL_DIR / "flaggo-service-observability-profile-v1.json"
)
TELEMETRY_SCHEMA = OTEL_DIR / "flaggo-telemetry-schema-1.0.0.yaml"
CANONICALIZATION_VECTORS = (
    CONTRACTS / "conformance" / "canonicalization-vectors-v1.json"
)
STRICT_JSON_VECTORS = CONTRACTS / "conformance" / "strict-json-vectors-v1.json"
MANAGEMENT_DIGEST_VECTORS = CONTRACTS / "conformance" / "management-digests-v5.json"

SCHEMA_ID_PREFIX = "https://flaggo.dev/contracts/schemas/"
SCHEMA_FILES = [
    "runtime-models-v4.schema.json",
    "management-models-v4.schema.json",
    "management-models-v5.schema.json",
    "deployment-models-v3.schema.json",
    "problem-details-v4.schema.json",
    "telemetry-events-v1.schema.json",
    "telemetry-events-v2.schema.json",
    "telemetry-query-result-v1.schema.json",
    "otlp-http-profile-v2.schema.json",
    "service-observability-profile-v1.schema.json",
    "evidence-value-v1.schema.json",
    "evidence-query-result-v1.schema.json",
    "evidence-query-result-v2.schema.json",
]
OPENAPI_FILES = [
    "flaggo-runtime-v4.yaml",
    "flaggo-management-v4.yaml",
    "flaggo-management-v5.yaml",
]
FIXTURE_REQUIRED_KEYS = {"name", "invariant", "request", "expected"}
DIGEST_PATTERN = re.compile(r"^sha256:[0-9a-f]{64}$")
RUNTIME_PATH_PATTERN = re.compile(
    r"^/v4/tenants/[^/]+/applications/[^/]+/environments/[^/]+/decision-contracts/[^/]+/versions/(?P<digest>sha256:[0-9a-f]{64})/decisions$"
)
EXACT_VERSION_PATH_PATTERN = re.compile(
    r"^/v[45]/tenants/[^/]+/applications/[^/]+/environments/[^/]+/decision-contracts/[^/]+/versions/(?P<digest>sha256:[0-9a-f]{64})$"
)


class Report:
    def __init__(self) -> None:
        self.errors: list[str] = []
        self.checks = 0

    def check(self, ok: bool, message: str) -> bool:
        self.checks += 1
        if not ok:
            self.errors.append(message)
        return ok

    def fail(self, message: str) -> None:
        self.errors.append(message)


def validate_analysis_action_guards(profile: dict, registry: Registry, rep: Report) -> None:
    mutations = [
        ("missing action identity", "logEvents", "eventName",
         "flaggo.analysis.action.started", "requiredAttributes",
         "flaggo.analysis.action.id", "remove"),
        ("missing measured duration", "spans", "name",
         "flaggo.analysis.action", "requiredAttributes",
         "flaggo.analysis.action.duration_ms", "remove"),
        ("invented thinking state", "attributes", "name",
         "flaggo.analysis.action.outcome", "allowedValues", "thinking", "append"),
        ("fabricated start success", "logEvents", "eventName",
         "flaggo.analysis.action.started", "outcomes", "success", "append"),
        ("wrong producer scope", "logEvents", "eventName",
         "flaggo.analysis.action.completed", "scopes",
         ["flaggo.decision-service"], "set"),
        ("unbounded metric dimension", "attributes", "name",
         "flaggo.analysis.query.digest", "metricDimension", True, "set"),
        ("unregistered action detail", "logEvents", "eventName",
         "flaggo.analysis.action.completed", "conditionalAttributes",
         {"name": "flaggo.executable.digest", "when": "when-known"}, "append"),
        ("invented agent profile", "attributes", "name",
         "flaggo.analysis.profile", "allowedValues", "coordinator", "append"),
        ("cycle-identified profile metric", "metrics", "name",
         "flaggo.analysis.profile.selections", "requiredAttributes",
         "flaggo.analysis.cycle.id", "append"),
    ]
    for label, section, key, name, field, value, operation in mutations:
        modified = deepcopy(profile)
        definition = next(
            (item for item in modified.get(section, []) if item.get(key) == name),
            None,
        )
        if definition is None:
            rep.fail(f"analysis-action guard '{label}': missing baseline definition")
            continue
        if operation == "set":
            definition[field] = value
        elif operation == "append":
            definition[field].append(value)
        elif value in definition.get(field, []):
            definition[field].remove(value)
        else:
            rep.fail(f"analysis-action guard '{label}': missing baseline attribute")
            continue
        negative = Report()
        validate_service_observability_profile(modified, registry, negative)
        rep.check(
            bool(negative.errors),
            f"analysis-action guard '{label}': invalid profile was accepted",
        )


def reject_duplicate_object_keys(pairs: list[tuple[str, object]]) -> dict:
    value = {}
    for key, item in pairs:
        if key in value:
            raise ValueError(f"duplicate JSON object key '{key}'")
        value[key] = item
    return value


def strict_json_loads(value: str):
    return json.loads(
        value,
        object_pairs_hook=reject_duplicate_object_keys,
        parse_constant=lambda constant: (_ for _ in ()).throw(
            ValueError(f"non-finite JSON number '{constant}' is forbidden")
        ),
    )


def load_json(path: Path):
    return strict_json_loads(path.read_text(encoding="utf-8"))


def validate_telemetry_schema(rep: Report) -> None:
    context = f"otel-schema:{TELEMETRY_SCHEMA.name}"
    try:
        document = load_json(TELEMETRY_SCHEMA)
    except Exception as exc:  # noqa: BLE001
        rep.fail(f"{context}: does not parse: {exc}")
        return

    rep.check(
        document.get("file_format") == "1.1.0",
        f"{context}: file_format must be 1.1.0",
    )
    schema_url = "https://flaggo.dev/schemas/telemetry/1.0.0"
    rep.check(
        document.get("schema_url") == schema_url,
        f"{context}: schema_url must be {schema_url}",
    )
    versions = document.get("versions")
    rep.check(
        isinstance(versions, dict) and set(versions) == {"1.0.0"},
        f"{context}: initial schema must define only version 1.0.0",
    )
    if not isinstance(versions, dict) or "1.0.0" not in versions:
        return

    version = versions["1.0.0"]
    rep.check(
        isinstance(version, dict),
        f"{context}: version 1.0.0 must be an object",
    )
    if not isinstance(version, dict):
        return
    for section in ("all", "logs"):
        changes = version.get(section, {}).get("changes")
        rep.check(
            changes == [],
            f"{context}: initial {section} changes must be empty",
        )


def validate_otlp_profile(
    profile: dict,
    registry: Registry,
    rep: Report,
) -> None:
    context = f"otlp-profile:{OTLP_PROFILE.name}"
    validate_body(
        profile,
        "otlp-http-profile-v2.schema.json",
        registry,
        rep,
        context,
    )

    signals = profile.get("signals", [])
    by_name = {
        signal.get("name"): signal
        for signal in signals
        if isinstance(signal, dict)
    }
    expected_signals = {
        "logs": (
            "/v1/logs",
            "resourceLogs",
            "opentelemetry.proto.collector.logs.v1.ExportLogsServiceRequest",
            "opentelemetry.proto.collector.logs.v1.ExportLogsServiceResponse",
        ),
        "metrics": (
            "/v1/metrics",
            "resourceMetrics",
            "opentelemetry.proto.collector.metrics.v1.ExportMetricsServiceRequest",
            "opentelemetry.proto.collector.metrics.v1.ExportMetricsServiceResponse",
        ),
        "traces": (
            "/v1/traces",
            "resourceSpans",
            "opentelemetry.proto.collector.trace.v1.ExportTraceServiceRequest",
            "opentelemetry.proto.collector.trace.v1.ExportTraceServiceResponse",
        ),
    }
    rep.check(
        set(by_name) == set(expected_signals) and len(signals) == 3,
        f"{context}: logs, metrics, and traces must each appear exactly once",
    )
    for name, expected in expected_signals.items():
        signal = by_name.get(name, {})
        actual = (
            signal.get("path"),
            signal.get("jsonRoot"),
            signal.get("requestType"),
            signal.get("responseType"),
        )
        rep.check(
            actual == expected,
            f"{context}: {name} signal mapping does not match OTLP",
        )

    encodings = {
        item.get("contentType"): item.get("wireEncoding")
        for item in profile.get("encodings", [])
        if isinstance(item, dict)
    }
    rep.check(
        encodings
        == {
            "application/x-protobuf": "protobuf",
            "application/json": "protobuf-json",
        },
        f"{context}: both standard OTLP/HTTP encodings are required",
    )
    rep.check(
        set(profile.get("compression", [])) == {"identity", "gzip"},
        f"{context}: identity and gzip compression are required",
    )
    rep.check(
        set(profile.get("failure", {}).get("retryableStatuses", []))
        == {429, 502, 503, 504},
        f"{context}: retryable statuses must match OTLP/HTTP",
    )
    rep.check(
        profile.get("success", {}).get("partialSuccess") is False,
        f"{context}: durable inbox acknowledgement requires full-request success",
    )


def validate_service_observability_profile(
    profile: dict,
    registry: Registry,
    rep: Report,
) -> None:
    context = (
        "service-observability-profile:"
        f"{SERVICE_OBSERVABILITY_PROFILE.name}"
    )
    validate_body(
        profile,
        "service-observability-profile-v1.schema.json",
        registry,
        rep,
        context,
    )

    scopes = profile.get("scopes", [])
    scope_names = [
        scope.get("name")
        for scope in scopes
        if isinstance(scope, dict)
    ]
    expected_scopes = {
        "flaggo.contract-service",
        "flaggo.decision-service",
        "flaggo.otel-ingestion",
        "flaggo.evidence-materializer",
        "flaggo.async-analysis",
    }
    rep.check(
        set(scope_names) == expected_scopes
        and len(scope_names) == len(expected_scopes),
        f"{context}: each Phase 4 service scope must appear exactly once",
    )
    for scope in scopes:
        if not isinstance(scope, dict):
            continue
        rep.check(
            set(scope.get("signals", [])) == {"logs", "metrics", "traces"},
            f"{context}: scope '{scope.get('name')}' must support all signals",
        )

    attributes = profile.get("attributes", [])
    attribute_names = [
        attribute.get("name")
        for attribute in attributes
        if isinstance(attribute, dict)
    ]
    rep.check(
        len(attribute_names) == len(set(attribute_names)),
        f"{context}: attribute names must be unique",
    )
    attributes_by_name = {
        attribute.get("name"): attribute
        for attribute in attributes
        if isinstance(attribute, dict) and attribute.get("name")
    }
    exact_identifiers = {
        "flaggo.request.correlation_id",
        "flaggo.contract.name",
        "flaggo.contract.digest",
        "flaggo.executable.digest",
        "flaggo.candidate.digest",
        "flaggo.batch.id",
        "flaggo.analysis.cycle.id",
        "flaggo.analysis.attempt.id",
        "flaggo.analysis.action.id",
        "flaggo.analysis.query.digest",
        "flaggo.analysis.artifact.digest",
        "flaggo.analysis.tool_call.id",
        "flaggo.analysis.session.id",
    }
    for name in exact_identifiers:
        definition = attributes_by_name.get(name)
        rep.check(
            isinstance(definition, dict),
            f"{context}: missing exact identifier '{name}'",
        )
        if isinstance(definition, dict):
            rep.check(
                definition.get("metricDimension") is False,
                f"{context}: exact identifier '{name}' cannot be a metric dimension",
            )
            rep.check(
                definition.get("cardinality") == "unbounded",
                f"{context}: exact identifier '{name}' must be classified unbounded",
            )

    bounded_outcomes = set(
        attributes_by_name.get("flaggo.operation.outcome", {}).get(
            "allowedValues",
            [],
        )
    )
    rep.check(
        bool(bounded_outcomes),
        f"{context}: flaggo.operation.outcome must define bounded values",
    )

    def validate_signal_references(
        definitions: list,
        name_key: str,
        signal_kind: str,
    ) -> dict[str, dict]:
        names = [
            definition.get(name_key)
            for definition in definitions
            if isinstance(definition, dict)
        ]
        rep.check(
            len(names) == len(set(names)),
            f"{context}: {signal_kind} names must be unique",
        )
        by_name = {
            definition.get(name_key): definition
            for definition in definitions
            if isinstance(definition, dict) and definition.get(name_key)
        }
        for name, definition in by_name.items():
            unknown_scopes = set(definition.get("scopes", [])) - expected_scopes
            rep.check(
                not unknown_scopes,
                f"{context}: {signal_kind} '{name}' references unknown scopes "
                f"{sorted(unknown_scopes)}",
            )
            required = set(definition.get("requiredAttributes", []))
            conditional = {
                item.get("name")
                for item in definition.get("conditionalAttributes", [])
                if isinstance(item, dict)
            }
            rep.check(
                not (required & conditional),
                f"{context}: {signal_kind} '{name}' repeats required and "
                "conditional attributes",
            )
            unknown_attributes = (
                required | conditional
            ) - set(attributes_by_name)
            rep.check(
                not unknown_attributes,
                f"{context}: {signal_kind} '{name}' references unknown attributes "
                f"{sorted(unknown_attributes)}",
            )
            outcome_attribute = (
                "flaggo.analysis.action.outcome"
                if "flaggo.analysis.action.outcome" in required
                else "flaggo.operation.outcome"
            )
            declared_outcomes = set(
                attributes_by_name.get(outcome_attribute, {}).get(
                    "allowedValues", []
                )
            )
            unknown_outcomes = (
                set(definition.get("outcomes", [])) - declared_outcomes
            )
            rep.check(
                not unknown_outcomes,
                f"{context}: {signal_kind} '{name}' references unknown outcomes "
                f"{sorted(unknown_outcomes)}",
            )
        return by_name

    spans_by_name = validate_signal_references(
        profile.get("spans", []),
        "name",
        "span",
    )
    logs_by_name = validate_signal_references(
        profile.get("logEvents", []),
        "eventName",
        "log event",
    )

    action_attributes = {
        "flaggo.contract.name",
        "flaggo.contract.digest",
        "flaggo.analysis.cycle.id",
        "flaggo.analysis.attempt.id",
        "flaggo.analysis.action.id",
        "flaggo.analysis.action.kind",
        "flaggo.analysis.action.outcome",
    }
    action_kinds = {
        "session.start", "session.run", "provider.request",
        "evidence.describe", "evidence.sql", "python.run",
        "artifact.read", "artifact.write", "artifact.append", "proposal.submit",
    }
    terminal_outcomes = {
        "success", "failed", "timeout", "cancelled", "interrupted",
        "superseded", "handoff", "no_change", "no_candidate",
    }
    rep.check(
        set(attributes_by_name.get("flaggo.analysis.action.kind", {}).get(
            "allowedValues", []
        )) == action_kinds,
        f"{context}: action kinds must describe registered trusted boundaries",
    )
    rep.check(
        set(attributes_by_name.get("flaggo.analysis.action.outcome", {}).get(
            "allowedValues", []
        )) == terminal_outcomes | {"running"},
        f"{context}: action outcomes must distinguish starts and terminal observations",
    )
    for name, definition, terminal in [
        ("flaggo.analysis.action", spans_by_name.get("flaggo.analysis.action", {}), True),
        ("flaggo.analysis.action.started", logs_by_name.get("flaggo.analysis.action.started", {}), False),
        ("flaggo.analysis.action.completed", logs_by_name.get("flaggo.analysis.action.completed", {}), True),
    ]:
        expected_attributes = action_attributes | (
            {"flaggo.analysis.action.duration_ms"} if terminal else set()
        )
        rep.check(
            set(definition.get("requiredAttributes", [])) == expected_attributes,
            f"{context}: '{name}' requires exact action correlation and measured terminal duration",
        )
        rep.check(
            set(definition.get("outcomes", [])) == (
                terminal_outcomes if terminal else {"running"}
            ),
            f"{context}: '{name}' must not fabricate a terminal start or a running completion",
        )
        rep.check(
            definition.get("scopes") == ["flaggo.async-analysis"],
            f"{context}: '{name}' belongs to Async Analysis",
        )
    for name, definition in attributes_by_name.items():
        if name.startswith("flaggo.analysis.") and name not in {
            "flaggo.analysis.cycle.id", "flaggo.analysis.attempt.id",
            "flaggo.analysis.profile"
        }:
            rep.check(
                definition.get("metricDimension") is False,
                f"{context}: action metadata '{name}' is not a metric dimension",
            )
    action_metadata = {
        "flaggo.analysis.profile",
        "flaggo.analysis.query.digest",
        "flaggo.analysis.result.rows",
        "flaggo.analysis.result.bytes",
        "flaggo.analysis.artifact.digest",
        "flaggo.analysis.tool_call.id",
        "flaggo.analysis.session.id",
        "flaggo.failure.category",
    }
    agent_profile = attributes_by_name.get("flaggo.analysis.profile", {})
    rep.check(
        agent_profile.get("metricDimension") is True
        and agent_profile.get("cardinality") == "bounded"
        and set(agent_profile.get("allowedValues", [])) == {"proposer", "reviewer", "general"},
        f"{context}: agent profiles must have exactly three bounded metric values",
    )
    profile_metric = next(
        (metric for metric in profile.get("metrics", [])
         if metric.get("name") == "flaggo.analysis.profile.selections"),
        {},
    )
    rep.check(
        profile_metric.get("requiredAttributes") == ["flaggo.analysis.profile"]
        and profile_metric.get("optionalAttributes") == [],
        f"{context}: profile selections must not have identity or content dimensions",
    )
    for definition in [
        spans_by_name.get("flaggo.analysis.action", {}),
        logs_by_name.get("flaggo.analysis.action.started", {}),
        logs_by_name.get("flaggo.analysis.action.completed", {}),
    ]:
        conditional = {
            item.get("name")
            for item in definition.get("conditionalAttributes", [])
            if isinstance(item, dict)
        }
        rep.check(
            conditional <= action_metadata,
            f"{context}: action details may contain only allowlisted operational metadata",
        )

    for name in {
        "flaggo.candidate.submit",
        "flaggo.candidate.activate",
        "flaggo.decision.evaluate",
        "flaggo.analysis.cycle",
    }:
        required = set(spans_by_name.get(name, {}).get("requiredAttributes", []))
        rep.check(
            {
                "flaggo.contract.name",
                "flaggo.contract.digest",
            }
            <= required,
            f"{context}: span '{name}' must require exact contract identity",
        )

    for name in {
        "flaggo.analysis.cycle.completed",
        "flaggo.analysis.cycle.failed",
        "flaggo.candidate.admitted",
        "flaggo.candidate.rejected",
        "flaggo.activation.completed",
        "flaggo.activation.rejected",
    }:
        required = set(logs_by_name.get(name, {}).get("requiredAttributes", []))
        rep.check(
            {
                "flaggo.contract.name",
                "flaggo.contract.digest",
            }
            <= required,
            f"{context}: log event '{name}' must require exact contract identity",
        )

    metrics = profile.get("metrics", [])
    metric_names = [
        metric.get("name")
        for metric in metrics
        if isinstance(metric, dict)
    ]
    rep.check(
        len(metric_names) == len(set(metric_names)),
        f"{context}: metric names must be unique",
    )
    for metric in metrics:
        if not isinstance(metric, dict):
            continue
        name = metric.get("name")
        unknown_scopes = set(metric.get("scopes", [])) - expected_scopes
        rep.check(
            not unknown_scopes,
            f"{context}: metric '{name}' references unknown scopes "
            f"{sorted(unknown_scopes)}",
        )
        required = set(metric.get("requiredAttributes", []))
        optional = set(metric.get("optionalAttributes", []))
        rep.check(
            not (required & optional),
            f"{context}: metric '{name}' repeats required and optional attributes",
        )
        metric_attributes = required | optional
        unknown_attributes = metric_attributes - set(attributes_by_name)
        rep.check(
            not unknown_attributes,
            f"{context}: metric '{name}' references unknown attributes "
            f"{sorted(unknown_attributes)}",
        )
        for attribute_name in metric_attributes - unknown_attributes:
            definition = attributes_by_name[attribute_name]
            rep.check(
                definition.get("metricDimension") is True
                and definition.get("cardinality") in {"fixed", "bounded"},
                f"{context}: metric '{name}' uses unsafe dimension "
                f"'{attribute_name}'",
            )
        instrument = metric.get("instrument")
        rep.check(
            metric.get("monotonic") is (instrument == "counter"),
            f"{context}: metric '{name}' monotonic does not match "
            f"instrument '{instrument}'",
        )

    resource = profile.get("resource", {})
    required_resource_names = {
        item.get("name")
        for item in resource.get("requiredAttributes", [])
        if isinstance(item, dict)
    }
    rep.check(
        required_resource_names
        == {
            "service.name",
            "service.namespace",
            "service.version",
            "service.instance.id",
        },
        f"{context}: required Resource identity is incomplete",
    )
    rep.check(
        set(resource.get("forbiddenAttributes", []))
        == {
            "flaggo.tenant",
            "flaggo.application",
            "flaggo.environment",
        },
        f"{context}: application routing authority must be forbidden",
    )

    export = profile.get("export", {})
    rep.check(
        set(export.get("signals", [])) == {"logs", "metrics", "traces"},
        f"{context}: export must include logs, metrics, and traces",
    )
    rep.check(
        export.get("protocol") == "http/protobuf",
        f"{context}: export protocol must be OTLP HTTP/protobuf",
    )
    rep.check(
        export.get("ingestionSelfExport") == "reject-own-local-receiver",
        f"{context}: OTel Ingestion self-export must be rejected",
    )

    rep.check(
        profile.get("schemaUrl", {}).get("emit") is False,
        f"{context}: schemaUrl emission must remain disabled until publication",
    )
    rep.check(
        profile.get("health", {}).get("backgroundWorkers")
        == "process-and-telemetry-observed",
        f"{context}: background workers must not gain implicit HTTP health",
    )
    required_redactions = {
        "complete DecisionContract documents",
        "complete RuntimeInput values",
        "complete RuntimeDecision result values",
        "OTLP request payloads",
        "Evidence Store observation payloads",
        "analysis prompts or model output",
        "HTTP request or response bodies",
        "HTTP header values",
        "database statements",
        "credentials, tokens, or secrets",
    }
    forbidden_content = set(
        profile.get("redaction", {}).get("forbiddenContent", [])
    )
    rep.check(
        required_redactions <= forbidden_content,
        f"{context}: redaction contract is incomplete",
    )


def flaggo_event_semantic_errors(body) -> list[str]:
    errors = []
    if not isinstance(body, dict):
        return errors
    attributes = body.get("attributes")
    if not isinstance(attributes, dict):
        return errors

    if body.get("eventName") == "flaggo.decision.received":
        result_json = attributes.get("flaggo.result.json")
        result_hash = attributes.get("flaggo.result.hash")
        if not isinstance(result_json, str) or not isinstance(result_hash, str):
            return errors
        try:
            strict_json_loads(result_json)
        except Exception as exc:  # noqa: BLE001
            errors.append(f"flaggo.result.json is not strict JSON: {exc}")
            return errors
        expected_hash = "sha256:" + hashlib.sha256(
            result_json.encode("utf-8")
        ).hexdigest()
        if result_hash != expected_hash:
            errors.append(
                "flaggo.result.hash does not match flaggo.result.json"
            )
    return errors


def validate_flaggo_event(body, rep: Report, context: str) -> None:
    errors = flaggo_event_semantic_errors(body)
    for error in errors:
        rep.fail(f"{context}: {error}")
    if not errors:
        rep.check(True, "")


def decode_base64(value, rep: Report, context: str) -> bytes | None:
    if not isinstance(value, str):
        rep.fail(f"{context}: bodyBase64 must be a string")
        return None
    try:
        return base64.b64decode(value, validate=True)
    except (ValueError, binascii.Error) as exc:
        rep.fail(f"{context}: bodyBase64 is invalid: {exc}")
        return None


def read_varint(data: bytes, offset: int) -> tuple[int, int]:
    value = 0
    shift = 0
    while offset < len(data) and shift < 70:
        byte = data[offset]
        offset += 1
        value |= (byte & 0x7F) << shift
        if not byte & 0x80:
            return value, offset
        shift += 7
    raise ValueError("invalid protobuf varint")


def has_length_delimited_field_one(data: bytes) -> bool:
    offset = 0
    found = False
    while offset < len(data):
        key, offset = read_varint(data, offset)
        field_number = key >> 3
        wire_type = key & 0x07
        if wire_type == 0:
            _, offset = read_varint(data, offset)
        elif wire_type == 1:
            offset += 8
        elif wire_type == 2:
            length, offset = read_varint(data, offset)
            end = offset + length
            if end > len(data):
                raise ValueError("length-delimited field exceeds payload")
            found = found or field_number == 1
            offset = end
        elif wire_type == 5:
            offset += 4
        else:
            raise ValueError(f"unsupported protobuf wire type {wire_type}")
        if offset > len(data):
            raise ValueError("protobuf field exceeds payload")
    return found


def validate_otlp_fixture(
    fixture: dict,
    profile: dict,
    rep: Report,
    context: str,
) -> None:
    if fixture.get("otlpProfile") != profile.get("profile"):
        rep.fail(f"{context}: unknown OTLP profile")
        return
    rep.check(
        fixture.get("otlpProfileVersion") == profile.get("version"),
        f"{context}: fixture must select the current explicit OTLP profile revision",
    )

    signal_name = fixture.get("otlpSignal")
    signal = next(
        (
            item
            for item in profile.get("signals", [])
            if item.get("name") == signal_name
        ),
        None,
    )
    rep.check(signal is not None, f"{context}: unsupported OTLP signal")
    if signal is None:
        return

    request = fixture.get("request", {})
    expected = fixture.get("expected", {})
    rep.check(
        request.get("method") == "POST"
        and request.get("path") == signal.get("path"),
        f"{context}: request route does not match the profile signal",
    )
    request_headers = request.get("headers", {})
    expected_headers = expected.get("headers", {})
    content_type = request_headers.get("Content-Type")
    supported_types = {
        item.get("contentType") for item in profile.get("encodings", [])
    }
    rep.check(
        content_type in supported_types,
        f"{context}: request Content-Type is absent from the profile",
    )
    content_encoding = request_headers.get("Content-Encoding", "identity")
    rep.check(
        content_encoding in profile.get("compression", []),
        f"{context}: request Content-Encoding is absent from the profile",
    )
    rep.check(
        expected.get("status") == profile.get("success", {}).get("status"),
        f"{context}: success status does not match the profile",
    )
    rep.check(
        expected_headers.get("Content-Type") == content_type,
        f"{context}: response Content-Type must match the request",
    )

    protocol = fixture.get("protocol", "json")
    if protocol == "json":
        rep.check(
            content_type == "application/json",
            f"{context}: JSON fixture must use application/json",
        )
        body = request.get("body")
        json_root = signal.get("jsonRoot")
        rep.check(
            isinstance(body, dict) and isinstance(body.get(json_root), list),
            f"{context}: JSON body must contain {json_root}[]",
        )
        rep.check(
            expected.get("body") == {},
            f"{context}: full-success JSON response must be an empty message",
        )
        return

    rep.check(
        protocol == "base64" and content_type == "application/x-protobuf",
        f"{context}: binary fixture must use base64 and application/x-protobuf",
    )
    request_bytes = decode_base64(
        request.get("bodyBase64"),
        rep,
        f"{context} request",
    )
    decode_base64(
        expected.get("bodyBase64"),
        rep,
        f"{context} expected",
    )
    if request_bytes is None:
        return
    if content_encoding == "gzip":
        try:
            request_bytes = gzip.decompress(request_bytes)
        except (OSError, EOFError, zlib.error) as exc:
            rep.fail(f"{context}: invalid gzip request: {exc}")
            return
    try:
        valid_envelope = has_length_delimited_field_one(request_bytes)
    except ValueError as exc:
        rep.fail(f"{context}: invalid protobuf request: {exc}")
        return
    rep.check(
        valid_envelope,
        f"{context}: protobuf request lacks an export envelope",
    )


def build_registry(rep: Report) -> Registry:
    resources = []
    for name in SCHEMA_FILES:
        path = SCHEMAS_DIR / name
        if not path.exists():
            rep.fail(f"missing schema file: {path}")
            continue
        try:
            schema = load_json(path)
            Draft202012Validator.check_schema(schema)
        except Exception as exc:  # noqa: BLE001
            rep.fail(f"invalid Draft 2020-12 schema {name}: {exc}")
            continue
        rep.check(True, "")
        resources.append(
            (
                SCHEMA_ID_PREFIX + name,
                Resource.from_contents(schema, default_specification=DRAFT202012),
            )
        )
    return Registry().with_resources(resources)


def validator_for_ref(
    schema_ref: str,
    registry: Registry,
) -> Draft202012Validator:
    file_part, separator, pointer = schema_ref.partition("#")
    target = SCHEMA_ID_PREFIX + file_part
    if separator:
        target += "#" + pointer
    return Draft202012Validator(
        {"$ref": target},
        registry=registry,
        format_checker=FormatChecker(),
    )


def validate_body(
    body,
    schema_ref: str,
    registry: Registry,
    rep: Report,
    context: str,
) -> None:
    try:
        errors = sorted(
            validator_for_ref(schema_ref, registry).iter_errors(body),
            key=lambda error: list(error.path),
        )
    except Exception as exc:  # noqa: BLE001
        rep.fail(f"{context}: could not validate against {schema_ref}: {exc}")
        return
    if errors:
        first = errors[0]
        location = "/".join(str(part) for part in first.path)
        rep.fail(
            f"{context}: body invalid against {schema_ref} at "
            f"'/{location}': {first.message}"
        )
    else:
        rep.check(True, "")


def expect_rejected(
    body,
    schema_ref: str,
    registry: Registry,
    rep: Report,
    context: str,
) -> None:
    try:
        accepted = validator_for_ref(schema_ref, registry).is_valid(body)
    except Exception as exc:  # noqa: BLE001
        rep.fail(
            f"{context}: could not run negative validation against "
            f"{schema_ref}: {exc}"
        )
        return
    rep.check(
        not accepted,
        f"{context}: body was expected to be rejected by {schema_ref}",
    )


def resolve_pointer(document, pointer: str):
    node = document
    for raw in pointer.split("/"):
        if not raw:
            continue
        token = raw.replace("~1", "/").replace("~0", "~")
        node = node[int(token)] if isinstance(node, list) else node[token]
    return node


def replace_pointer(document, pointer: str, value) -> None:
    tokens = [
        raw.replace("~1", "/").replace("~0", "~")
        for raw in pointer.split("/")
        if raw
    ]
    parent = document
    for token in tokens[:-1]:
        parent = parent[int(token)] if isinstance(parent, list) else parent[token]
    final = tokens[-1]
    if isinstance(parent, list):
        parent[int(final)] = value
    else:
        parent[final] = value


def collect_refs(node, refs: list[str]) -> None:
    if isinstance(node, dict):
        for key, value in node.items():
            if key == "$ref" and isinstance(value, str):
                refs.append(value)
            else:
                collect_refs(value, refs)
    elif isinstance(node, list):
        for item in node:
            collect_refs(item, refs)


def absolutize_external_refs(node, base_dir: Path) -> None:
    if isinstance(node, dict):
        ref = node.get("$ref")
        if isinstance(ref, str) and not ref.startswith("#"):
            file_part, separator, pointer = ref.partition("#")
            absolute = (base_dir / file_part).resolve().as_uri()
            node["$ref"] = absolute + (separator + pointer if separator else "")
        for value in node.values():
            absolutize_external_refs(value, base_dir)
    elif isinstance(node, list):
        for item in node:
            absolutize_external_refs(item, base_dir)


def check_ref_resolves(
    ref: str,
    document,
    base_dir: Path,
    rep: Report,
    context: str,
) -> None:
    file_part, _, pointer = ref.partition("#")
    if file_part:
        target_path = (base_dir / file_part).resolve()
        if not target_path.exists():
            rep.fail(f"{context}: $ref target file not found: {ref}")
            return
        try:
            target = load_json(target_path)
        except Exception as exc:  # noqa: BLE001
            rep.fail(f"{context}: $ref target does not parse: {ref}: {exc}")
            return
    else:
        target = document
    if pointer:
        try:
            resolve_pointer(target, pointer)
        except Exception:  # noqa: BLE001
            rep.fail(f"{context}: $ref pointer does not resolve: {ref}")
            return
    rep.check(True, "")


def validate_openapi(path: Path, rep: Report) -> None:
    context = f"openapi:{path.name}"
    try:
        document = load_json(path)
    except Exception as exc:  # noqa: BLE001
        rep.fail(f"{context}: does not parse: {exc}")
        return

    version = str(document.get("openapi", ""))
    rep.check(
        version.startswith("3.1"),
        f"{context}: OpenAPI version must be 3.1.x, got '{version}'",
    )
    try:
        validation_document = deepcopy(document)
        absolutize_external_refs(validation_document, path.parent)
        validate_spec(validation_document)
        rep.check(True, "")
    except Exception as exc:  # noqa: BLE001
        rep.fail(f"{context}: OpenAPI 3.1 validation failed: {exc}")

    paths = document.get("paths")
    rep.check(
        isinstance(paths, dict) and bool(paths),
        f"{context}: at least one path is required",
    )
    operation_ids: set[str] = set()
    for route, item in (paths or {}).items():
        for method, operation in item.items():
            if method not in {
                "get",
                "put",
                "post",
                "delete",
                "patch",
                "options",
                "head",
            }:
                continue
            operation_id = operation.get("operationId")
            rep.check(
                bool(operation_id),
                f"{context}: {method.upper()} {route} missing operationId",
            )
            if operation_id:
                rep.check(
                    operation_id not in operation_ids,
                    f"{context}: duplicate operationId '{operation_id}'",
                )
                operation_ids.add(operation_id)
            rep.check(
                bool(operation.get("responses")),
                f"{context}: {method.upper()} {route} missing responses",
            )

    refs: list[str] = []
    collect_refs(document, refs)
    for ref in sorted(set(refs)):
        check_ref_resolves(ref, document, path.parent, rep, context)


def load_openapi_operations() -> list[dict]:
    operations = []
    for name in OPENAPI_FILES:
        document = load_json(OPENAPI_DIR / name)
        for route, item in document["paths"].items():
            pattern = "^" + re.sub(r"\{[^}]+\}", r"[^/]+", route) + "$"
            for method, operation in item.items():
                if method not in {
                    "get",
                    "put",
                    "post",
                    "delete",
                    "patch",
                    "options",
                    "head",
                }:
                    continue
                scopes = {
                    scope
                    for requirement in operation.get(
                        "security",
                        document.get("security", []),
                    )
                    for scope in requirement.get("oauth2", [])
                }
                operations.append(
                    {
                        "method": method.upper(),
                        "route": route,
                        "pattern": re.compile(pattern),
                        "responses": set(operation["responses"]),
                        "scopes": scopes,
                    }
                )
    return operations


def match_operation(
    method: str,
    path: str,
    operations: list[dict],
) -> dict | None:
    return next(
        (
            operation
            for operation in operations
            if operation["method"] == method
            and operation["pattern"].fullmatch(path)
        ),
        None,
    )


def canonical_json_bytes(value) -> bytes:
    return rfc8785.dumps(value)


def validate_canonicalization_vectors(rep: Report) -> None:
    vectors = load_json(CANONICALIZATION_VECTORS).get("vectors", [])
    rep.check(bool(vectors), "canonicalization vector set is empty")
    for vector in vectors:
        try:
            number_model = vector.get("numberModel", "native")
            if number_model not in ("native", "binary64"):
                raise ValueError(f"unsupported numberModel {number_model!r}")
            value = vector["input"]
            if number_model == "binary64":
                value = json.loads(
                    json.dumps(value, allow_nan=False), parse_int=float
                )
            actual = canonical_json_bytes(value).decode("utf-8")
        except Exception as exc:  # noqa: BLE001
            rep.fail(
                f"canonicalization vector '{vector.get('name')}' failed: {exc}"
            )
            continue
        rep.check(
            actual == vector["expected"],
            f"canonicalization vector '{vector.get('name')}' mismatch: "
            f"{actual!r}",
        )


def validate_strict_json_vectors(rep: Report) -> None:
    vectors = load_json(STRICT_JSON_VECTORS).get("vectors", [])
    rep.check(bool(vectors), "strict JSON vector set is empty")
    for vector in vectors:
        try:
            strict_json_loads(vector["input"])
        except ValueError:
            accepted = False
        else:
            accepted = True
        rep.check(
            accepted == vector["accepted"],
            f"strict JSON vector '{vector['name']}' acceptance mismatch",
        )


def normalize_contract(contract: dict) -> dict:
    normalized = deepcopy(contract)

    def normalize_schema(schema: dict) -> None:
        schema.pop("description", None)
        if "required" in schema:
            schema["required"].sort(key=lambda name: name.encode("utf-16-be"))
        if isinstance(schema.get("items"), dict):
            normalize_schema(schema["items"])
        for property_schema in schema.get("properties", {}).values():
            normalize_schema(property_schema)

    for attribute in normalized.get("attributes", []):
        normalize_schema(attribute["schema"])
    normalize_schema(normalized["result"]["schema"])
    for rule in normalized.get("authoredExecutable", {}).get("rules", []):
        rule.pop("description", None)
    for evidence in normalized.get("learning", {}).get("evidence", []):
        evidence.pop("description", None)
    for guardrail in (
        normalized.get("learning", {})
        .get("objective", {})
        .get("guardrails", [])
    ):
        guardrail.pop("description", None)

    normalized["attributes"] = sorted(
        normalized.get("attributes", []),
        key=lambda item: item["name"],
    )
    learning = normalized.get("learning")
    if learning is not None:
        learning["evidence"] = sorted(
            learning.get("evidence", []),
            key=lambda item: item["name"],
        )
        for item in learning["evidence"]:
            item["correlateBy"] = sorted(item.get("correlateBy", []))
    return normalized


def contract_digest(contract: dict) -> str:
    """Digest a scoped definition whose CEL expressions are already canonical."""
    canonical = canonical_json_bytes(normalize_contract(contract))
    return f"sha256:{hashlib.sha256(canonical).hexdigest()}"


def validate_management_digests(registry: Registry, rep: Report) -> None:
    vectors = load_json(MANAGEMENT_DIGEST_VECTORS)["vectors"]
    rep.check(bool(vectors), "management digest vector set is empty")
    schema = "management-models-v5.schema.json#/$defs/DecisionContract"
    for vector in vectors:
        context = f"management digest:{vector['name']}"
        contracts = vector["contracts"]
        rep.check(bool(contracts), f"{context}: missing definitions")
        for index, contract in enumerate(contracts):
            label = f"{context}[{index}]"
            validate_body(contract, schema, registry, rep, label)
            actual = contract_digest(contract)
            rep.check(
                actual == vector["contractDigest"],
                f"{label}: expected {vector['contractDigest']}, got {actual}",
            )


def validate_issue_paths(fixture: dict, rep: Report, context: str) -> None:
    request_body = fixture.get("request", {}).get("body")
    response_body = fixture.get("expected", {}).get("body")
    if not isinstance(request_body, dict) or not isinstance(response_body, dict):
        return
    for issue in response_body.get("issues", []):
        pointer = issue.get("path")
        if not isinstance(pointer, str):
            continue
        try:
            resolve_pointer(request_body, pointer)
        except Exception:  # noqa: BLE001
            rep.fail(
                f"{context}: issue '{issue.get('code')}' path does not "
                f"resolve in the request: {pointer}"
            )
        else:
            rep.check(True, "")


def validate_fixture(
    path: Path,
    registry: Registry,
    operations: list[dict],
    otlp_profile: dict,
    rep: Report,
) -> dict | None:
    context = f"fixture:{path.relative_to(CONTRACTS)}"
    try:
        fixture = load_json(path)
    except Exception as exc:  # noqa: BLE001
        rep.fail(f"{context}: does not parse: {exc}")
        return None

    missing = FIXTURE_REQUIRED_KEYS - set(fixture)
    rep.check(not missing, f"{context}: missing keys {sorted(missing)}")
    if missing:
        return fixture

    request = fixture["request"]
    expected = fixture["expected"]
    rep.check(bool(request.get("method")), f"{context}: request.method required")
    rep.check(bool(request.get("path")), f"{context}: request.path required")
    rep.check(
        isinstance(request.get("headers", {}), dict),
        f"{context}: request.headers must be an object",
    )
    is_otlp = bool(fixture.get("otlpProfile"))
    if not fixture.get("sdkLocal"):
        rep.check(
            isinstance(expected.get("status"), int),
            f"{context}: expected.status required",
        )
        rep.check(
            isinstance(expected.get("headers", {}), dict),
            f"{context}: expected.headers must be an object",
        )
        if not fixture.get("schemaNegative") and not is_otlp:
            correlation_id = expected.get("headers", {}).get(
                "X-Flaggo-Correlation-Id"
            )
            rep.check(
                bool(correlation_id),
                f"{context}: every HTTP response requires "
                "X-Flaggo-Correlation-Id",
            )
            supplied = request.get("headers", {}).get("X-Flaggo-Correlation-Id")
            if supplied is not None:
                rep.check(
                    correlation_id == supplied,
                    f"{context}: response must echo the supplied "
                    "X-Flaggo-Correlation-Id",
                )

    if (
        not fixture.get("sdkLocal")
        and not fixture.get("schemaNegative")
        and not is_otlp
    ):
        operation = match_operation(
            request.get("method"),
            request.get("path"),
            operations,
        )
        rep.check(
            operation is not None,
            f"{context}: request does not match an OpenAPI operation",
        )
        if operation is not None:
            status = str(expected.get("status"))
            rep.check(
                status in operation["responses"]
                or "default" in operation["responses"],
                f"{context}: HTTP {status} is absent from responses for "
                f"{operation['method']} {operation['route']}",
            )

    protocol = fixture.get("protocol", "json")
    rep.check(
        protocol == "json" or (is_otlp and protocol == "base64"),
        f"{context}: unsupported fixture protocol",
    )

    request_schema = fixture.get("requestSchema")
    if request_schema and "body" in request:
        validate_body(
            request["body"],
            request_schema,
            registry,
            rep,
            f"{context} request",
        )
        if request_schema.startswith("telemetry-events-v1.schema.json"):
            validate_flaggo_event(request["body"], rep, f"{context} request")

    response_schema = fixture.get("responseSchema")
    if response_schema and "body" in expected:
        validate_body(
            expected["body"],
            response_schema,
            registry,
            rep,
            f"{context} expected",
        )

    if fixture.get("schemaNegative"):
        samples = fixture.get("rejectedSamples", [])
        rep.check(
            bool(samples),
            f"{context}: schemaNegative fixture needs rejectedSamples",
        )
        for index, sample in enumerate(samples):
            schema_ref = sample.get("schemaRef")
            rep.check(
                bool(schema_ref),
                f"{context}: rejectedSamples[{index}] needs schemaRef",
            )
            if schema_ref:
                expect_rejected(
                    sample.get("body"),
                    schema_ref,
                    registry,
                    rep,
                    f"{context} rejectedSamples[{index}]",
                )

        for index, mutation in enumerate(
            fixture.get("rejectedFixtureMutations", [])
        ):
            source = load_json(FIXTURES_DIR / mutation["fixture"])
            body = deepcopy(
                resolve_pointer(
                    source,
                    mutation.get("sourcePointer", "/expected/body"),
                )
            )
            replace_pointer(body, mutation["path"], mutation.get("value"))
            expect_rejected(
                body,
                mutation["schemaRef"],
                registry,
                rep,
                f"{context} rejectedFixtureMutations[{index}]",
            )

        for index, mutation in enumerate(
            fixture.get("acceptedFixtureMutations", [])
        ):
            source = load_json(FIXTURES_DIR / mutation["fixture"])
            body = deepcopy(
                resolve_pointer(
                    source,
                    mutation.get("sourcePointer", "/expected/body"),
                )
            )
            replace_pointer(body, mutation["path"], mutation.get("value"))
            validate_body(
                body,
                mutation["schemaRef"],
                registry,
                rep,
                f"{context} acceptedFixtureMutations[{index}]",
            )

        for index, sample in enumerate(
            fixture.get("semanticRejectedSamples", [])
        ):
            schema_ref = sample.get("schemaRef")
            body = sample.get("body")
            rep.check(
                bool(schema_ref),
                f"{context}: semanticRejectedSamples[{index}] needs schemaRef",
            )
            if not schema_ref:
                continue
            validate_body(
                body,
                schema_ref,
                registry,
                rep,
                f"{context} semanticRejectedSamples[{index}] structure",
            )
            rep.check(
                bool(flaggo_event_semantic_errors(body)),
                f"{context}: semanticRejectedSamples[{index}] was "
                "semantically accepted",
            )

        for index, raw_json in enumerate(
            fixture.get("rejectedJsonDocuments", [])
        ):
            try:
                strict_json_loads(raw_json)
            except ValueError:
                rep.check(True, "")
            else:
                rep.fail(
                    f"{context}: rejectedJsonDocuments[{index}] parsed as "
                    "strict JSON"
                )

    if is_otlp:
        validate_otlp_fixture(fixture, otlp_profile, rep, context)

    validate_issue_paths(fixture, rep, context)
    return fixture


def iter_contract_versions(node):
    if isinstance(node, dict):
        if {
            "name",
            "contractDigest",
            "activeExecutableDigest",
            "contract",
        }.issubset(node):
            yield node
        for value in node.values():
            yield from iter_contract_versions(value)
    elif isinstance(node, list):
        for value in node:
            yield from iter_contract_versions(value)


def validate_v3_identities(fixtures: list[dict], rep: Report) -> None:
    for fixture in fixtures:
        context = f"fixture:{fixture.get('name')}"
        request = fixture.get("request", {})
        expected = fixture.get("expected", {})
        request_body = request.get("body")
        response_body = expected.get("body")

        if (
            isinstance(request_body, dict)
            and {"name", "expression_syntax", "result"}.issubset(request_body)
            and isinstance(response_body, dict)
            and response_body.get("status") == "valid"
        ):
            rep.check(
                response_body.get("contractDigest")
                == contract_digest(request_body),
                f"{context}: validation digest does not identify the "
                "canonical DecisionContract",
            )

        for version in iter_contract_versions(response_body):
            contract = version["contract"]
            rep.check(
                version["name"] == contract.get("name"),
                f"{context}: version name differs from contract name",
            )
            rep.check(
                version["contractDigest"] == contract_digest(contract),
                f"{context}: version digest does not identify its "
                "canonical DecisionContract",
            )
            rep.check(
                bool(
                    DIGEST_PATTERN.fullmatch(
                        version["activeExecutableDigest"]
                    )
                ),
                f"{context}: active executable digest is not canonical",
            )

        if fixture.get("responseSchema", "").endswith(
            "#/$defs/CurrentContractCatalog"
        ):
            entries = response_body.get("contracts", [])
            ordering = []
            digests = set()
            for entry in entries:
                contract = entry["contract"]
                authority = contract["authority"]
                digest = entry["contractDigest"]
                rep.check(
                    digest == contract_digest(contract),
                    f"{context}: catalog digest does not identify its "
                    "canonical authority-bound DecisionContract",
                )
                rep.check(
                    digest not in digests,
                    f"{context}: catalog repeats contract digest '{digest}'",
                )
                digests.add(digest)
                ordering.append(
                    (
                        authority["tenant"],
                        authority["application"],
                        authority["environment"],
                        contract["name"],
                        digest,
                    )
                )
            rep.check(
                ordering == sorted(ordering),
                f"{context}: catalog entries are not in deterministic "
                "authority/name/digest order",
            )

        runtime_match = RUNTIME_PATH_PATTERN.fullmatch(
            request.get("path", "")
        )
        if (
            runtime_match
            and expected.get("status") == 200
            and isinstance(response_body, dict)
        ):
            rep.check(
                response_body.get("contractDigest")
                == runtime_match.group("digest"),
                f"{context}: runtime response digest differs from the "
                "exact-version route",
            )

        exact_match = EXACT_VERSION_PATH_PATTERN.fullmatch(
            request.get("path", "")
        )
        if (
            exact_match
            and expected.get("status") == 200
            and isinstance(response_body, dict)
        ):
            rep.check(
                response_body.get("contractDigest")
                == exact_match.group("digest"),
                f"{context}: exact-version response digest differs from "
                "the route",
            )

        location = expected.get("headers", {}).get("Location")
        if (
            request.get("method") == "PUT"
            and expected.get("status") == 201
            and isinstance(response_body, dict)
        ):
            expected_location = (
                request["path"]
                + f"/versions/{response_body.get('contractDigest')}"
            )
            rep.check(
                location == expected_location,
                f"{context}: Location does not identify the created version",
            )


def receipt_inputs(event: dict, registry: Registry) -> dict:
    """JSON Schema contentSchema is annotation-only; check the embedded JSON too."""
    schema = "telemetry-events-v2.schema.json"
    validator_for_ref(schema, registry).validate(event)
    if int(event.get("timeUnixNano", "0")) >= 2**64:
        raise ValueError("OTLP event time exceeds uint64")
    errors = flaggo_event_semantic_errors(event)
    if errors:
        raise ValueError("; ".join(errors))
    inputs = strict_json_loads(event["attributes"]["flaggo.input.attributes.json"])
    validator_for_ref(schema + "#/$defs/DecisionInputs", registry).validate(inputs)
    return inputs


def receipt_event(record: dict) -> dict:
    attributes = {item["key"]: item["value"]["stringValue"] for item in record["attributes"]}
    if len(attributes) != len(record["attributes"]):
        raise ValueError("duplicate SDK log attribute")
    event = {"eventName": record["eventName"], "attributes": attributes}
    if "timeUnixNano" in record:
        event["timeUnixNano"] = record["timeUnixNano"]
    return event


def json_values_equal(left, right) -> bool:
    """Compare parsed JSON without imposing digest integer limits or equating true with 1."""
    if isinstance(left, dict) and isinstance(right, dict):
        return left.keys() == right.keys() and all(json_values_equal(left[k], right[k]) for k in left)
    if isinstance(left, list) and isinstance(right, list):
        return len(left) == len(right) and all(json_values_equal(a, b) for a, b in zip(left, right))
    if isinstance(left, bool) or isinstance(right, bool):
        return left is right
    return left == right


def compact_row_bytes(rows: list[dict]) -> int:
    return sum(
        len(json.dumps(row, separators=(",", ":"), ensure_ascii=False).encode("utf-8"))
        for row in rows
    )


def validate_application_telemetry(registry: Registry, rep: Report) -> set[Path]:
    root = FIXTURES_DIR / "telemetry-v2"
    corpus = load_json(root / "application.json")
    saved = load_json(root / "saved-result.json")
    schema = "telemetry-query-result-v1.schema.json"
    validate_body(saved, schema, registry, rep, "telemetry result")
    rep.check(saved["scope"]["authority"] == corpus["authority"], "telemetry result scope mismatch")
    row_bytes = compact_row_bytes(saved["rows"])
    rep.check(
        row_bytes == saved["rowBytes"] <= saved["limits"]["maxRowBytes"]
        and len(saved["rows"]) <= saved["limits"]["maxRows"],
        "telemetry result exceeds limits or misreports bytes",
    )
    for alias, source in corpus["reads"]["sources"].items():
        validate_body(source, schema + "#/$defs/Source", registry, rep, alias)

    for alias, target in corpus["targets"].items():
        validate_body(target, schema + "#/$defs/Target", registry, rep, alias)
        if alias in corpus["definitions"]:
            contract = dict(corpus["definitions"][alias], authority=corpus["authority"])
        else:
            deploy = load_json(FIXTURES_DIR / "management-v5" / f"deploy-{alias.lower()}.json")
            contract = deploy["request"]["body"]
        validate_body(contract, "management-models-v5.schema.json#/$defs/DecisionContract", registry, rep, alias)
        rep.check(
            contract["authority"] == corpus["authority"]
            and contract["name"] == target["contractName"]
            and contract_digest(contract) == target["contractDigest"],
            f"{alias}: inconsistent release binding",
        )

    sdk = corpus["sdk"]
    validate_body(sdk["serializedRequest"], "runtime-models-v4.schema.json#/$defs/RuntimeInput", registry, rep, "SDK request")
    expected = {k: v for k, v in sdk["serializedRequest"]["attributes"].items() if k != "_random"}
    export = load_json(root / "forwarded-logs.json")["request"]["body"]
    receipts = [
        record for resource in export["resourceLogs"] for group in resource["scopeLogs"]
        if group["scope"]["name"] == "@flaggo/sdk" for record in group["logRecords"]
    ]
    rep.check(len(receipts) == sdk["expectedReceipts"] == 1, "expected one receipt after transport retries")
    for record in receipts:
        try:
            event = receipt_event(record)
            inputs = receipt_inputs(event, registry)
        except Exception as exc:  # noqa: BLE001
            rep.fail(f"invalid SDK receipt: {exc}")
            continue
        rep.check(
            json_values_equal(inputs, expected),
            "receipt differs from serialized application attributes",
        )
        attrs = event["attributes"]
        target = corpus["targets"][sdk["target"]]
        executable = {"contractDigest": target["contractDigest"], "kind": "rules", "rules": []}
        rep.check(
            attrs["flaggo.contract.name"] == target["contractName"]
            and attrs["flaggo.contract.digest"] == target["contractDigest"]
            and attrs["flaggo.executable.digest"] == "sha256:" + hashlib.sha256(canonical_json_bytes(executable)).hexdigest()
            and attrs["flaggo.evaluation.source"] == "default"
            and strict_json_loads(attrs["flaggo.result.json"]) == corpus["definitions"][sdk["target"]]["result"]["default"],
            "receipt does not match the target and default executable",
        )
    return {(root / name).resolve() for name in ("application.json", "saved-result.json")}


def validate_evidence_corpora(registry: Registry, rep: Report) -> set[Path]:
    scalar_path = FIXTURES_DIR / "evidence-value-v1.json"
    result_path = FIXTURES_DIR / "evidence-query-result-v1.json"
    current_result_path = FIXTURES_DIR / "evidence-query-result-v2.json"
    query_path = FIXTURES_DIR / "evidence-query-sqlite-v1.json"
    browser_path = FIXTURES_DIR / "browser-record-bindings-v1.json"
    browser = load_json(browser_path)
    rep.check(
        browser["profile"] == "flaggo.browser-record-bindings-conformance/v1"
        and browser["signal"] == "traces"
        and browser["authorization"]["source"]["class"] == "browser-reported",
        "ordered browser binding corpus must exercise classified traces",
    )
    expected_cases = {
        "span-A-event-A-event-B": ([0, 1, 2], "valid", 3),
        "missing-event-binding": ([0, 2], "valid", 0),
        "swapped-events-same-count": ([0, 2, 1], "valid", 0),
        "parent-bound-event-unbound": ([0, 1, 2], "invalid", 0),
    }
    rep.check(
        len(browser["cases"]) == len(expected_cases) and {
            case["name"]: (case["recordIndexes"], case["receiverTargets"], case["projectionCount"])
            for case in browser["cases"]
        } == expected_cases,
        "browser binding corpus must cover ordered, missing, swapped, and unbound event cases",
    )
    scalar = load_json(scalar_path)
    validator = validator_for_ref("evidence-value-v1.schema.json", registry)
    for cell in scalar["valid"]:
        rep.check(validator.is_valid(cell), f"valid canonical cell rejected: {cell}")
        if cell["kind"] == "json":
            json.loads(cell["value"], parse_float=Decimal)
    for cell in scalar["invalid"]:
        rep.check(not validator.is_valid(cell), f"invalid canonical cell accepted: {cell}")
    for cell in scalar["invalidJsonText"]:
        try:
            json.loads(cell["value"], parse_float=Decimal)
        except ValueError:
            rep.check(True, "")
        else:
            rep.fail(f"invalid lexical JSON cell accepted: {cell}")
    result = load_json(result_path)
    current_result = load_json(current_result_path)
    v1 = validator_for_ref("evidence-query-result-v1.schema.json", registry)
    v2 = validator_for_ref("evidence-query-result-v2.schema.json", registry)
    rep.check(v2.is_valid(current_result), "saved v2 evidence result violates its schema")
    for name, valid in [("a" * 127 + "\n", True), ("a" * 128 + "\n", False),
                        ("sample\n\n", False), ("sam\nple", False), ("sample\r\n", False)]:
        artifact = {**current_result, "scope": {**current_result["scope"], "contractName": name}}
        saved = json.loads(json.dumps(artifact))
        rep.check(saved["scope"]["contractName"] == name and v2.is_valid(saved) == valid,
                  f"saved v2 artifact disagrees with exact historical contract name {name!r}")
    rep.check(
        not v2.is_valid({**current_result, "scope": result["scope"]})
        and not v1.is_valid({**result, "scope": current_result["scope"]}),
        "exact scope names must be required in v2 and absent in v1",
    )
    rep.check(
        v1.is_valid(result),
        "saved canonical evidence result violates its versioned schema",
    )
    rep.check(
        result["rowBytes"] == compact_row_bytes(result["rows"]),
        "saved evidence row-byte accounting differs from the profile",
    )
    query = load_json(query_path)
    telemetry_result = load_json(FIXTURES_DIR / "telemetry-v2" / "saved-result.json")
    rep.check(query["profile"] == telemetry_result["profile"], "query and result profiles disagree")
    required = {
        "source-time-filter", "ordered-projection", "grouped-count", "json-extraction",
        "named-cte", "empty-with-types", "int64-extremes", "numeric-looking-text",
        "finite-non-finite", "null-missing-json", "division-overflow-collation", "duplicate-aliases",
    }
    rep.check(
        {case["name"] for case in query["cases"]} == required and len(query["cases"]) == len(required),
        "query capability corpus must cover every required semantic category exactly once",
    )
    for case in query["cases"]:
        if case["expect"] == "invalidQuery":
            continue
        for row in case["expect"].get("rows", []):
            for cell in row.values():
                rep.check(validator.is_valid(cell), f"query corpus {case['name']} has an invalid canonical cell")
    return {path.resolve() for path in (scalar_path, result_path, current_result_path, query_path, browser_path)}


def main() -> int:
    rep = Report()

    document_paths = (
        list(SCHEMAS_DIR.glob("*.json"))
        + list(OPENAPI_DIR.glob("*.yaml"))
        + list(OTEL_DIR.glob("*.json"))
        + list(OTEL_DIR.glob("*.yaml"))
        + list(FIXTURES_DIR.rglob("*.json"))
        + [MANIFEST, CANONICALIZATION_VECTORS, STRICT_JSON_VECTORS, MANAGEMENT_DIGEST_VECTORS]
    )
    for path in document_paths:
        try:
            load_json(path)
            rep.check(True, "")
        except Exception as exc:  # noqa: BLE001
            rep.fail(f"parse error: {path}: {exc}")

    registry = build_registry(rep)
    capability_paths = validate_evidence_corpora(registry, rep)
    capability_paths.update(validate_application_telemetry(registry, rep))
    validate_telemetry_schema(rep)
    validate_canonicalization_vectors(rep)
    validate_management_digests(registry, rep)
    validate_strict_json_vectors(rep)

    for name in OPENAPI_FILES:
        validate_openapi(OPENAPI_DIR / name, rep)
    operations = load_openapi_operations()

    try:
        otlp_profile = load_json(OTLP_PROFILE)
    except Exception as exc:  # noqa: BLE001
        rep.fail(f"OTLP profile does not parse: {exc}")
        otlp_profile = {}
    if otlp_profile:
        validate_otlp_profile(otlp_profile, registry, rep)

    try:
        service_observability_profile = load_json(
            SERVICE_OBSERVABILITY_PROFILE
        )
    except Exception as exc:  # noqa: BLE001
        rep.fail(f"service observability profile does not parse: {exc}")
        service_observability_profile = {}
    if service_observability_profile:
        validate_service_observability_profile(
            service_observability_profile,
            registry,
            rep,
        )
        validate_analysis_action_guards(
            service_observability_profile, registry, rep,
        )

    try:
        manifest = load_json(MANIFEST)
    except Exception as exc:  # noqa: BLE001
        rep.fail(f"manifest does not parse: {exc}")
        print_report(rep)
        return 1

    cases = manifest.get("cases", [])
    declared_capabilities = {(CONTRACTS / name).resolve() for name in manifest.get("capabilityCorpora", [])}
    rep.check(declared_capabilities == capability_paths, "manifest capability corpora do not match validated evidence corpora")
    rep.check(bool(cases), "manifest has no cases")
    rep.check(
        manifest.get("totalCases") == len(cases),
        f"manifest totalCases is {manifest.get('totalCases')}, "
        f"expected {len(cases)}",
    )

    indexed_paths: set[Path] = set()
    manifest_by_path: dict[Path, dict] = {}
    names: set[str] = set()
    covered: set[int] = set()
    for case in cases:
        name = case.get("name")
        rep.check(bool(name), "manifest case missing name")
        if name:
            rep.check(
                name not in names,
                f"duplicate case name in manifest: {name}",
            )
            names.add(name)
        relative = case.get("file")
        rep.check(bool(relative), f"manifest case '{name}' missing file")
        if relative:
            path = (CONTRACTS / relative).resolve()
            rep.check(
                path.exists(),
                f"manifest case '{name}' file not found: {relative}",
            )
            rep.check(
                path not in indexed_paths,
                f"fixture indexed more than once: {relative}",
            )
            indexed_paths.add(path)
            manifest_by_path[path] = case
        covered.update(int(scenario) for scenario in case.get("scenarios", []))

    on_disk = {path.resolve() for path in FIXTURES_DIR.rglob("*.json")}
    for path in sorted(on_disk - indexed_paths - capability_paths):
        rep.fail(
            "fixture on disk not indexed in manifest: "
            f"{path.relative_to(CONTRACTS)}"
        )
    for path in sorted(indexed_paths - on_disk):
        rep.fail(
            "manifest indexes a missing fixture: "
            f"{path.relative_to(CONTRACTS)}"
        )

    required = set(manifest.get("coveredScenarios", []))
    rep.check(
        manifest.get("requiredScenarioCount") == len(required),
        "manifest requiredScenarioCount does not match coveredScenarios",
    )
    rep.check(
        not (required - covered),
        f"required scenarios not covered by fixtures: "
        f"{sorted(required - covered)}",
    )

    loaded_fixtures: list[dict] = []
    for path in sorted(on_disk - capability_paths):
        fixture = validate_fixture(
            path,
            registry,
            operations,
            otlp_profile,
            rep,
        )
        if fixture is None:
            continue
        loaded_fixtures.append(fixture)
        declared = set(
            fixture.get("scenarios", [fixture.get("scenario")])
        )
        indexed = set(manifest_by_path.get(path, {}).get("scenarios", []))
        rep.check(
            declared == indexed,
            f"fixture:{path.relative_to(CONTRACTS)}: declared scenarios "
            f"{sorted(declared)} do not match manifest {sorted(indexed)}",
        )

    validate_v3_identities(loaded_fixtures, rep)

    print_report(
        rep,
        {
            "schemas": len(SCHEMA_FILES),
            "openapi_docs": len(OPENAPI_FILES),
            "otel_profiles": 2,
            "fixtures": len(on_disk),
            "manifest_cases": len(cases),
            "capability_corpora": len(capability_paths),
            "scenarios_covered": len(covered & required),
        },
    )
    return 1 if rep.errors else 0


def print_report(rep: Report, extra: dict | None = None) -> None:
    print("=" * 68)
    print("Flaggo contract validation")
    print("=" * 68)
    if extra:
        for key, value in extra.items():
            print(f"  {key:20s}: {value}")
    print(f"  checks_run          : {rep.checks}")
    if rep.errors:
        print(f"\nFAILED with {len(rep.errors)} error(s):")
        for error in rep.errors:
            print(f"  - {error}")
    else:
        print("\nAll checks passed.")


if __name__ == "__main__":
    sys.exit(main())
