import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { parseFlaggoRuntimeConfiguration } from "@flaggo/sdk/configuration";
import { createContractClient } from "@flaggo/sdk/management";
import { createFlaggoSpanProcessor } from "@flaggo/sdk/opentelemetry";
import { createDecisionClient, FlaggoHttpError, SDK_VERSION, type DecisionSpec, type FetchLike, type FlaggoTelemetryLogger } from "@flaggo/sdk/runtime";
import configuration from "./configuration.js";
import deployment from "./deployment.js";
import decision from "./decision.js";
import rateLimit from "./rateLimit.js";
import receipt from "./receipt.js";

function exchange(baseUrl: string, fixture: typeof deployment | typeof decision | typeof rateLimit): FetchLike {
  return async (url, init) => {
    assert.equal(decodeURIComponent(String(url)), baseUrl + fixture.request.path);
    assert.equal(init?.method, fixture.request.method);
    assert.deepEqual(JSON.parse(String(init.body)), fixture.request.body);
    return new Response(JSON.stringify(fixture.expected.body), fixture.expected);
  };
}
const config = parseFlaggoRuntimeConfiguration(configuration.expected.body);
assert.equal(typeof createFlaggoSpanProcessor, "function");
const managed = await createContractClient({
  baseUrl: config.services.contractServiceUrl, authority: config.authority,
  fetch: exchange(config.services.contractServiceUrl, deployment),
}).deploy(deployment.request.body);
assert.deepEqual(managed.value, deployment.expected.body);
assert.equal(managed.metadata.status, 201);

// The deployment and runtime golden cases are independent, not versions of one resource.
const name = deployment.request.body.name;
const runtimeConfig = { ...config, bindings: { [name]: { contractDigest: decision.expected.body.contractDigest } } };
type Decisions = { [name]: DecisionSpec<{ user_id: string; recovery_failures: number }, number> };
const received: Parameters<FlaggoTelemetryLogger["emit"]>[0][] = [];
let current: typeof decision | typeof rateLimit = decision;
const client = createDecisionClient<Decisions>({
  runtimeConfig, random: () => decision.request.body.attributes._random,
  telemetry: { logger: { emit: record => received.push(record) } },
  retry: { maxAttempts: 1 },
  fetch: (url, init) => exchange(config.services.decisionServiceUrl, current)(url, init),
});
const { _random, ...attributes } = decision.request.body.attributes;
const result = await client.decide(name, { attributes });
const value: number = result.value.result;
assert.deepEqual(result.value, decision.expected.body);
assert.equal(result.metadata.correlationId, decision.expected.headers["X-Flaggo-Correlation-Id"]);
const [record] = received;
assert.ok(record?.attributes);
assert.match(String(record.attributes["flaggo.decision.id"]), /^[0-9a-f]{8}-(?:[0-9a-f]{4}-){3}[0-9a-f]{12}$/u);
assert.deepEqual(received, [{
  eventName: receipt.request.body.eventName,
  attributes: {
    "flaggo.signal": receipt.request.body.attributes["flaggo.signal"],
    "flaggo.decision.id": record.attributes["flaggo.decision.id"],
    "flaggo.contract.name": name, "flaggo.contract.digest": result.value.contractDigest,
    "flaggo.executable.digest": result.value.executableDigest,
    "flaggo.result.json": JSON.stringify(value),
    "flaggo.result.hash": `sha256:${createHash("sha256").update(JSON.stringify(value)).digest("hex")}`,
    "flaggo.evaluation.source": "rule", "flaggo.evaluation.rule": decision.expected.body.evaluation.rule,
    "flaggo.request.correlation_id": result.metadata.correlationId,
    "flaggo.correlation.user_id": attributes.user_id,
    "flaggo.correlation.recovery_failures": attributes.recovery_failures,
  },
}]);
current = rateLimit;
await assert.rejects(client.decide(name, { attributes: { user_id: attributes.user_id } }), error => {
  assert.ok(error instanceof FlaggoHttpError);
  assert.deepEqual(error.problem, rateLimit.expected.body);
  assert.equal(error.response.status, 429);
  return true;
});
assert.equal(received.length, 1, "failed decisions must not emit receipts");
console.log(`Packed @flaggo/sdk ${SDK_VERSION}: strict consumer build, scoped PUT, exact POST, receipt and 429 passed.`);
