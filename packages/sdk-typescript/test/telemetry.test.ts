import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import type { LogRecord } from "@opentelemetry/api-logs";
import addFormatsModule from "ajv-formats";
import { Ajv2020 } from "ajv/dist/2020.js";
import { describe, expect, it, vi } from "vitest";

import application from "../../../contracts/fixtures/telemetry-v2/application.json" with { type: "json" };
import {
  createDecisionClient,
  recordDecisionReceived,
  type DecisionBindings,
  type DecisionSpec,
  type FetchLike,
  type FlaggoTelemetryLogger,
  type RuntimeDecision,
} from "../src/runtime/index.js";
import { runtimeConfiguration } from "./runtime-configuration.js";

const contractDigest =
  "sha256:0000000000000000000000000000000000000000000000000000000000000000";
const executableDigest =
  "sha256:1111111111111111111111111111111111111111111111111111111111111111";
const repositoryRoot = resolve(import.meta.dirname, "../../..");
const telemetryEventValidator = addFormatsModule.default(new Ajv2020({
  allErrors: true,
  strict: true,
  strictRequired: false,
})).addSchema(JSON.parse(readFileSync(
  resolve(repositoryRoot, "contracts/schemas/runtime-models-v4.schema.json"), "utf8",
)) as object).compile(JSON.parse(readFileSync(
  resolve(
    repositoryRoot,
    "contracts/schemas/telemetry-events-v2.schema.json",
  ),
  "utf8",
)) as object);

type Decisions = {
  readonly parallelism: DecisionSpec<{
    readonly queuePressure: number;
  }, number>;
};

const bindings: DecisionBindings<Decisions> = {
  parallelism: { contractDigest },
};
const runtimeConfig = runtimeConfiguration(bindings);

function decision(result = 4): RuntimeDecision<number> {
  return {
    contractDigest,
    executableDigest,
    result,
    evaluation: { source: "rule", rule: "queue-pressure" },
  };
}

function jsonResponse(body: unknown): Response {
  return new Response(JSON.stringify(body), {
    status: 200,
    headers: {
      "Content-Type": "application/json",
      "X-Flaggo-Correlation-Id": "server-correlation",
    },
  });
}

function captureLogger(): {
  readonly logger: FlaggoTelemetryLogger;
  readonly records: LogRecord[];
} {
  const records: LogRecord[] = [];
  return {
    records,
    logger: {
      emit(record) {
        records.push(record);
      },
    },
  };
}

function expectContractEvent(record: LogRecord): void {
  const valid = telemetryEventValidator({
    eventName: record.eventName,
    timeUnixNano: `${record.timestamp}000000`,
    attributes: record.attributes,
  });
  expect(
    valid,
    JSON.stringify(telemetryEventValidator.errors, null, 2),
  ).toBe(true);
}

describe("runtime telemetry", () => {
  it("emits decision-received telemetry after a successful decide response", async () => {
    const telemetry = captureLogger();
    const fetch = vi.fn<FetchLike>(async () => jsonResponse(decision()));
    const client = createDecisionClient<Decisions>({
      runtimeConfig,
      fetch,
      random: () => 0.25,
      telemetry: { logger: telemetry.logger },
    });

    await client.decide("parallelism", {
      attributes: { queuePressure: 0.75 },
    });

    const record = expectSingle(telemetry.records);
    expect(record.eventName).toBe("flaggo.decision.received");
    expect(record.attributes).toMatchObject({
      "flaggo.signal": "decision.received",
      "flaggo.contract.name": "parallelism",
      "flaggo.contract.digest": contractDigest,
      "flaggo.executable.digest": executableDigest,
      "flaggo.result.json": "4",
      "flaggo.evaluation.source": "rule",
      "flaggo.evaluation.rule": "queue-pressure",
      "flaggo.request.correlation_id": "server-correlation",
      "flaggo.input.attributes.json": '{"queuePressure":0.75}',
    });
    expect(record.attributes?.["flaggo.decision.id"]).toEqual(expect.any(String));
    expect(record.attributes?.["flaggo.result.hash"]).toMatch(/^sha256:[0-9a-f]{64}$/u);
    expectContractEvent(record);
  });

  it("snapshots the sent inputs once, excluding SDK state, even across mutation and retry", async () => {
    const telemetry = captureLogger();
    const { serializedRequest, callerMutationAfterSend } = application.sdk;
    const { _random, ...original } = serializedRequest.attributes;
    const attributes = structuredClone(original);
    const fetch = vi.fn<FetchLike>(async () => {
      if (fetch.mock.calls.length === 1) {
        attributes.request.tags[0] = callerMutationAfterSend.value;
        return new Response(null, { status: 503 });
      }
      return jsonResponse({ ...decision(500), contractDigest: application.targets.T1.contractDigest });
    });
    const client = createDecisionClient<{ timeoutMs: DecisionSpec<typeof attributes, number> }>({
      runtimeConfig: runtimeConfiguration({
        timeoutMs: { contractDigest: application.targets.T1.contractDigest as `sha256:${string}` },
      }, { authority: application.authority }),
      fetch,
      random: () => _random,
      retry: { maxAttempts: 2, baseDelayMs: 0 },
      telemetry: { logger: telemetry.logger },
    });
    await client.decide("timeoutMs", { attributes, currentExposure: serializedRequest.currentExposure });
    expect(fetch.mock.calls.map(([, init]) => JSON.parse(String(init?.body))))
      .toEqual([serializedRequest, serializedRequest]);
    const record = expectSingle(telemetry.records);
    expectContractEvent(record);
    expect(JSON.parse(String(record.attributes?.["flaggo.input.attributes.json"]))).toEqual(original);
  });

  it("keeps multiple decisions individually identifiable", async () => {
    const telemetry = captureLogger();
    const fetch = vi.fn<FetchLike>()
      .mockResolvedValueOnce(jsonResponse(decision(4)))
      .mockResolvedValueOnce(jsonResponse(decision(8)));
    const client = createDecisionClient<Decisions>({
      runtimeConfig,
      fetch,
      telemetry: { logger: telemetry.logger },
    });

    await client.decide("parallelism");
    await client.decide("parallelism");

    expect(telemetry.records).toHaveLength(2);
    expect(telemetry.records[0]?.attributes?.["flaggo.input.attributes.json"]).toBe("{}");
    expect(telemetry.records[0]?.attributes?.["flaggo.decision.id"])
      .not.toBe(telemetry.records[1]?.attributes?.["flaggo.decision.id"]);
    expect(telemetry.records.map((record) => record.attributes?.["flaggo.result.json"]))
      .toEqual(["4", "8"]);
  });

  it("does not emit decision telemetry for failed decisions", async () => {
    const telemetry = captureLogger();
    const fetch = vi.fn<FetchLike>(async () => new Response(
      JSON.stringify({
        type: "https://flaggo.dev/problems/invalid-runtime-input",
        title: "Invalid runtime input",
        status: 400,
      }),
      {
        status: 400,
        headers: { "Content-Type": "application/problem+json" },
      },
    ));
    const client = createDecisionClient<Decisions>({
      runtimeConfig,
      fetch,
      telemetry: { logger: telemetry.logger },
    });

    await expect(client.decide("parallelism")).rejects.toThrow();

    expect(telemetry.records).toEqual([]);
  });

  it("rejects reserved or non-finite inputs to the direct receipt helper", () => {
    const telemetry = captureLogger();

    for (const inputAttributes of [{ queuePressure: Number.NaN }, { _random: 0.5 }]) {
      expect(() => recordDecisionReceived(telemetry.logger, {
        contractName: "parallelism",
        decision: decision(),
        inputAttributes,
      })).toThrow();
    }

    expect(telemetry.records).toEqual([]);
  });
});

function expectSingle<T>(values: readonly T[]): T {
  expect(values).toHaveLength(1);
  return values[0]!;
}
