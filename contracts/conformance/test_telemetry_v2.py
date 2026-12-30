"""Cross-check the staged telemetry vectors, not a live SDK or store adapter."""
import json
import sqlite3
import unittest
from contextlib import closing
from copy import deepcopy

from jsonschema import ValidationError

import validate


ROOT = validate.FIXTURES_DIR / "telemetry-v2"


class ApplicationTelemetryTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.registry = validate.build_registry(validate.Report())
        cls.corpus = validate.load_json(ROOT / "application.json")
        cls.export = validate.load_json(ROOT / "forwarded-logs.json")["request"]["body"]
        cls.saved = validate.load_json(ROOT / "saved-result.json")

    def test_forwarded_receipt_is_the_pre_retry_snapshot(self):
        sdk = self.corpus["sdk"]
        receipts = []
        ordinary = []
        for resource in self.export["resourceLogs"]:
            attrs = {a["key"]: a["value"]["stringValue"] for a in resource["resource"]["attributes"]}
            for key, value in self.corpus["authority"].items():
                self.assertEqual(value, attrs["flaggo." + key])
            for group in resource["scopeLogs"]:
                for record in group["logRecords"]:
                    if group["scope"]["name"] == "@flaggo/sdk":
                        receipts.append(validate.receipt_event(record))
                    else:
                        ordinary.append((group["scope"]["name"], record["eventName"], attrs.get("service.version")))
        self.assertEqual([503, 200], sdk["attempts"])
        self.assertEqual(1, len(receipts))
        event = receipts[0]
        self.assertEqual(self.corpus["activity"]["epochUnixNano"], event["timeUnixNano"])
        inputs = validate.receipt_inputs(event, self.registry)
        caller = deepcopy(sdk["serializedRequest"])
        del caller["attributes"]["_random"]
        self.assertEqual(caller["attributes"], inputs)
        mutation = sdk["callerMutationAfterSend"]
        validate.replace_pointer(caller, mutation["path"], mutation["value"])
        self.assertNotEqual(caller["attributes"], inputs)
        self.assertIsNone(inputs["hint"])
        self.assertNotIn("region", inputs)
        reads = self.corpus["reads"]
        source = reads["sources"]["request.completed"]
        self.assertEqual(ordinary, [
            (source["instrumentationScope"], source["signalName"], row["release"])
            for row in reads["observations"] if row["id"] in ("a", "b")
        ])

    def test_malformed_filtered_or_reserved_inputs_are_not_complete_snapshots(self):
        record = self.export["resourceLogs"][0]["scopeLogs"][0]["logRecords"][0]
        event = validate.receipt_event(record)
        key = "flaggo.input.attributes.json"
        del event["attributes"][key]
        with self.assertRaises(ValidationError):
            validate.receipt_inputs(event, self.registry)
        for text in self.corpus["sdk"]["invalidInputJson"]:
            with self.subTest(text=text), self.assertRaises((ValueError, ValidationError)):
                event["attributes"][key] = text
                validate.receipt_inputs(event, self.registry)
        event["attributes"][key] = "{}"
        del event["timeUnixNano"]
        self.assertEqual({}, validate.receipt_inputs(event, self.registry))
        event["timeUnixNano"] = str(2**64)
        with self.assertRaises(ValueError):
            validate.receipt_inputs(event, self.registry)

    def test_visibility_precedes_discovery_and_optional_filters(self):
        reads = self.corpus["reads"]
        grant = reads["grant"]
        environment = self.corpus["authority"]["environment"]
        scope_schema = validate.validator_for_ref("telemetry-query-result-v1.schema.json#/$defs/Scope", self.registry)
        for case in reads["cases"]:
            with self.subTest(name=case["name"]):
                filters = case["filter"].copy()
                requested = filters.pop("environment", environment)
                scope = {"authority": dict(self.corpus["authority"], environment=requested)}
                if "source" in filters:
                    scope["source"] = reads["sources"][filters["source"]]
                if "target" in filters:
                    scope["target"] = self.corpus["targets"][filters["target"]]
                if "release" in filters:
                    scope["release"] = filters["release"]
                scope_schema.validate(scope)
                bindings = [
                    b for b in grant["browserBindings"]
                    if all(filters.get(k, v) == v for k, v in b.items())
                ]
                if requested != environment or (
                    "source" in filters and filters["source"] not in grant["backendSources"] and not bindings
                ):
                    self.assertEqual("denied", case["error"])
                    self.assertNotIn("visible", case)
                    continue
                visible = []
                for row in reads["observations"]:
                    if row.get("environment", environment) != environment:
                        continue
                    if row["origin"] == "browser-reported":
                        if {"source": row["source"], "target": row["target"]} not in bindings:
                            continue
                    elif row["origin"] != "backend-reported" or row["source"] not in grant["backendSources"]:
                        continue
                    if all(row.get(k) == v for k, v in filters.items()):
                        visible.append(row)
                self.assertEqual(case["visible"], [row["id"] for row in visible])
                if "sources" in case:
                    self.assertCountEqual(case["sources"], {row["source"] for row in visible})

        target = self.corpus["targets"]["R1"]
        for partial in ({"contractName": target["contractName"]}, {"contractDigest": target["contractDigest"]}):
            self.assertFalse(scope_schema.is_valid(dict(self.saved["scope"], target=partial)))

    def test_saved_live_query_uses_lookahead_and_compact_row_bytes(self):
        reads = self.corpus["reads"]
        visible = next(case["visible"] for case in reads["cases"] if case["name"] == "discover")
        with closing(sqlite3.connect(":memory:")) as db:
            db.execute("CREATE TABLE observations(signal_name TEXT, service_version TEXT)")
            db.executemany("INSERT INTO observations VALUES (?, ?)", [
                (reads["sources"][row["source"]]["signalName"], row["release"])
                for row in reads["observations"] if row["id"] in visible
            ])
            cursor = db.execute(self.saved["normalizedSql"])
            names = [col[0] for col in cursor.description]
            self.assertEqual(names, [col["name"] for col in self.saved["columns"]])
            rows = [{
                name: {"kind": "null"} if value is None else {"kind": "text", "value": value}
                for name, value in zip(names, row)
            } for row in cursor]
        self.assertEqual(self.saved["rows"], rows[:self.saved["limits"]["maxRows"]])
        for case in [{"rows": len(self.saved["rows"]), "truncated": self.saved["truncated"]}, *reads["savedQueryCases"]]:
            if "fault" in case:  # Fault injection belongs to the adapter suite.
                continue
            limits = {**self.saved["limits"], **case.get("limits", {})}
            page = rows[:limits["maxRows"]]
            size = sum(len(json.dumps(row, separators=(",", ":")).encode()) for row in page)
            if size > limits["maxRowBytes"]:
                self.assertEqual("byte-limit", case["error"])
            else:
                self.assertEqual((case["rows"], case["truncated"]), (len(page), len(rows) > len(page)))

    def test_activity_is_per_accepted_target_not_per_release_or_delivery(self):
        activity = self.corpus["activity"]
        targets = self.corpus["targets"]
        releases = self.corpus["releases"]
        self.assertEqual({"A": ["R1", "T1"], "B": ["R2", "T1", "C1"]}, releases)
        self.assertEqual(4, len({(v["contractName"], v["contractDigest"]) for v in targets.values()}))
        environment = self.corpus["authority"]["environment"]
        for check in activity["passes"]:
            now = check["hour"]
            seen = set()
            last = {}
            for receipt in activity["receipts"]:
                inbox = receipt["inboxHour"]
                if receipt.get("projectedHour", inbox) > now or receipt.get("environment", environment) != environment:
                    continue
                alias = receipt["target"]
                name = targets[alias]["contractName"]
                if receipt.get("contractName", name) != name or receipt["id"] in seen:
                    continue
                seen.add(receipt["id"])
                if receipt["release"] is not None:
                    self.assertIn(alias, releases[receipt["release"]])
                if receipt["eventHour"] is not None:
                    effective = min(receipt["eventHour"], inbox)
                    last[alias] = max(effective, last.get(alias, effective))
            with self.subTest(hour=now):
                if "lastSeenHour" in check:
                    self.assertEqual(check["lastSeenHour"], last)
                self.assertCountEqual(check["active"], [k for k, hour in last.items() if now - 24 < hour <= now])
