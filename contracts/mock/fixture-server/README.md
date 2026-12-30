# Contract fixture server

This JSON mock serves exchanges listed in the [conformance manifest](../../conformance/fixture-manifest-v1.json), including staged Management v5 examples. Capability corpora, SDK-local and schema-negative cases are not selectable HTTP exchanges. Each request selects a fixed response; the mock does not store state between requests.

The Phase 3 runtime surface is JSON-only and contains decide plus health operations; there are no native OTLP fixture routes.
