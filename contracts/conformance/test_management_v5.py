import hashlib
import unittest

import validate


def fixture(name):
    return validate.load_json(validate.FIXTURES_DIR / "management-v5" / f"{name}.json")


def executable_digest(digest, rules):
    value = {"contractDigest": digest, "kind": "rules", "rules": rules}
    return "sha256:" + hashlib.sha256(validate.canonical_json_bytes(value)).hexdigest()


class ManagementV5Tests(unittest.TestCase):
    def test_required_uses_utf16_order_only_in_schemas(self):
        contract = fixture("deploy-r1")["request"]["body"]
        names = ["\ue000", "\U00010000"]
        contract["result"] = {
            "schema": {
                "type": "object",
                "properties": {
                    **{name: {"type": "integer"} for name in names},
                    "required": {"type": "array", "items": {"type": "string"}},
                },
                "additionalProperties": False,
                "required": names.copy(),
            },
            "default": {names[0]: 1, names[1]: 2, "required": names.copy()},
        }
        normalized = validate.normalize_contract(contract)["result"]
        self.assertEqual(names[::-1], normalized["schema"]["required"])
        self.assertEqual(names, normalized["default"]["required"])
        self.assertEqual(names, contract["result"]["schema"]["required"])
        original = validate.contract_digest(contract)
        contract["result"]["default"]["required"].reverse()
        self.assertNotEqual(original, validate.contract_digest(contract))

    def test_exchanges_use_the_schemas_selected_by_openapi(self):
        api = validate.load_json(validate.OPENAPI_DIR / "flaggo-management-v5.yaml")
        operations = validate.load_openapi_operations()

        def body_ref(component, media_type):
            if "$ref" in component:
                component = validate.resolve_pointer(api, component["$ref"][1:])
            return component["content"][media_type]["schema"]["$ref"]

        for path in (validate.FIXTURES_DIR / "management-v5").glob("*.json"):
            case = validate.load_json(path)
            if case.get("sdkLocal"):
                continue
            with self.subTest(case=case["name"]):
                request, expected = case["request"], case["expected"]
                match = validate.match_operation(request["method"], request["path"], operations)
                operation = api["paths"][match["route"]][request["method"].lower()]
                self.assertEqual("requestBody" in operation, "body" in request)
                if "body" in request:
                    self.assertEqual(
                        "../schemas/" + case["requestSchema"],
                        body_ref(operation["requestBody"], request["headers"]["Content-Type"]),
                    )
                response = operation["responses"][str(expected["status"])]
                self.assertEqual(
                    "../schemas/" + case["responseSchema"],
                    body_ref(response, expected["headers"]["Content-Type"]),
                )

    def test_objective_read_preserves_owner_text_and_distinguishes_denial_from_clear(self):
        for write, read in (("declare", "read"), ("clear", "absent")):
            put = fixture("objective-" + write)
            get = fixture("objective-" + read)
            self.assertEqual(put["request"]["path"], get["request"]["path"])
            self.assertEqual(put["request"]["body"], put["expected"]["body"])
            self.assertEqual(put["request"]["body"], get["expected"]["body"])
            self.assertEqual(200, get["expected"]["status"])
        self.assertIsNone(fixture("objective-absent")["expected"]["body"]["declaration"])
        denied = fixture("objective-denied")
        self.assertEqual(fixture("objective-absent")["request"], denied["request"])
        self.assertEqual(403, denied["expected"]["status"])
        self.assertNotIn("declaration", denied["expected"]["body"])

    def test_scoped_definitions_match_both_release_bindings_and_catalog(self):
        registry = validate.build_registry(validate.Report())
        authored = validate.validator_for_ref(
            "management-models-v5.schema.json#/$defs/DecisionContractDefinition", registry
        )
        entries = []
        for release in ("r1", "r2"):
            binding = fixture("binding-" + release)
            definition = binding["definition"]
            authored.validate(definition)
            scope = binding["request"]["body"]["authority"]
            scoped = dict(definition, authority=scope)
            deploy = fixture("deploy-" + release)
            self.assertEqual(scoped, deploy["request"]["body"])
            self.assertEqual(scoped, deploy["expected"]["body"]["contract"])
            digest = validate.contract_digest(scoped)
            config = binding["expected"]["body"]
            self.assertEqual(scope, config["authority"])
            self.assertEqual(digest, config["bindings"][definition["name"]]["contractDigest"])
            bootstrap = executable_digest(digest, [])
            self.assertEqual(bootstrap, deploy["expected"]["body"]["activeExecutableDigest"])
            entries.append({
                "name": definition["name"],
                "contractDigest": digest,
                "activeExecutableDigest": bootstrap,
            })
        self.assertNotEqual(entries[0]["contractDigest"], entries[1]["contractDigest"])
        self.assertEqual(
            sorted(entries, key=lambda entry: entry["contractDigest"]),
            fixture("catalog")["expected"]["body"]["versions"],
        )
        self.assertEqual(fixture("deploy-r1")["expected"]["body"], fixture("read-r1")["expected"]["body"])

    def test_each_activation_replaces_only_its_own_bootstrap_executable(self):
        for release, activation_case in (("r2", "activate-r2"), ("r1", "activate-dormant")):
            admission = fixture("admit-" + release)
            version = fixture("deploy-" + release)["expected"]
            digest = version["body"]["contractDigest"]
            request = admission["request"]
            receipt = admission["expected"]["body"]
            self.assertEqual(version["headers"]["Location"] + "/candidates", request["path"])
            self.assertEqual(digest, request["body"]["contractDigest"])
            self.assertEqual(digest, receipt["contractDigest"])
            self.assertEqual(executable_digest(digest, request["body"]["rules"]), receipt["executableDigest"])

            activation = fixture(activation_case)
            previous = version["body"]["activeExecutableDigest"]
            self.assertEqual(
                version["headers"]["Location"] + "/executables/" + receipt["executableDigest"] + "/activate",
                activation["request"]["path"],
            )
            self.assertEqual(previous, activation["request"]["body"]["expectedActiveExecutableDigest"])
            result = activation["expected"]["body"]
            self.assertEqual(previous, result["previousExecutableDigest"])
            self.assertEqual(0, result["supersededCandidateCount"])
            self.assertEqual(digest, result["contractDigest"])
            active = result["executable"]
            self.assertEqual(receipt["executableDigest"], active["executableDigest"])
            self.assertEqual(digest, active["contractDigest"])
            self.assertEqual(digest, active["executable"]["contractDigest"])
            self.assertEqual(request["body"]["rules"], active["executable"]["rules"])
            self.assertEqual(dict(request["body"]["provenance"], source="async-analysis"), active["provenance"])

    def test_sealed_targets_and_replay_survive_a_newer_version(self):
        first = fixture("admit-r1")
        second = fixture("admit-r2")
        sealed = first["request"]["body"]
        other = second["request"]["body"]["provenance"]
        self.assertEqual(sealed["provenance"]["workspaceId"], other["workspaceId"])
        self.assertNotEqual(sealed["provenance"]["cycleId"], other["cycleId"])
        moved = fixture("retarget")["request"]
        self.assertEqual(sealed, moved["body"])
        self.assertEqual(second["request"]["path"], moved["path"])
        rebound = fixture("rebind-cycle")["request"]["body"]
        self.assertEqual(dict(sealed, contractDigest=second["request"]["body"]["contractDigest"]), rebound)
        for name in ("retarget", "rebind-cycle", "conflict", "activation-conflict"):
            self.assertEqual(409, fixture(name)["expected"]["status"])
        activation = fixture("activate-dormant")
        self.assertEqual(activation["request"], fixture("activation-denied")["request"])
        self.assertEqual(403, fixture("activation-denied")["expected"]["status"])
        replay = fixture("replay-r1")
        self.assertEqual(first["request"], replay["request"])
        self.assertEqual(
            dict(first["expected"]["body"], created=False, lifecycleState="active"),
            replay["expected"]["body"],
        )
