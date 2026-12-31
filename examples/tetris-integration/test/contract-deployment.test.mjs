import assert from "node:assert/strict";
import { mkdtemp, mkdir, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";

import {
  InvalidFlaggoInputError,
} from "@flaggo/sdk/configuration";
import { InvalidFlaggoInputError as InvalidContractInputError } from "@flaggo/sdk/management";
import { deployContracts } from "../../contract-deployment.mjs";

const contractDigest =
  "sha256:0000000000000000000000000000000000000000000000000000000000000000";
const executableDigest =
  "sha256:1111111111111111111111111111111111111111111111111111111111111111";
const authority = {
  tenant: "local",
  application: "deployment-test",
  environment: "test",
};
const services = {
  contractServiceUrl: "https://contracts.test",
  decisionServiceUrl: "https://decisions.test",
  otlpIngestionUrl: "https://telemetry.test",
};
const contract = {
  name: "demo.interval",
  expression_syntax: "flaggo.cel/v1",
  attributes: [],
  result: {
    schema: {
      type: "number",
      minimum: 200,
      maximum: 1_500,
      multipleOf: 50,
    },
    default: 800,
  },
};
const deployedContract = {
  ...contract,
  authority,
};

async function fixture(fileName = "demo.interval.decision-contract.json") {
  const directory = await mkdtemp(join(tmpdir(), "flaggo-deploy-"));
  const contractsDirectory = join(directory, "flaggo", "contracts");
  await mkdir(contractsDirectory, { recursive: true });
  await writeFile(
    join(directory, "flaggo.deploy.json"),
    `${JSON.stringify({
      format: "flaggo.deploy/v2",
      authority,
      contracts: [`flaggo/contracts/${fileName}`],
    }, null, 2)}\n`,
  );
  await writeFile(
    join(contractsDirectory, fileName),
    `${JSON.stringify(contract, null, 2)}\n`,
  );
  return {
    directory,
    manifestPath: join(directory, "flaggo.deploy.json"),
  };
}

test("deployment manifest deploys each contract with one PUT", async () => {
  const files = await fixture();
  const requests = [];
  try {
    const result = await deployContracts({
      manifestPath: files.manifestPath,
      services,
      fetch: async (input, init) => {
        requests.push({ input, init });
        return new Response(JSON.stringify({
          name: contract.name,
          contractDigest,
          status: "ready",
          acceptedAt: "2026-09-27T12:00:00Z",
          activeExecutableDigest: executableDigest,
          contract: deployedContract,
        }), {
          status: 201,
          headers: { "Content-Type": "application/json" },
        });
      },
    });

    assert.equal(requests.length, 1);
    assert.equal(requests[0].init.method, "PUT");
    assert.equal(
      String(requests[0].input),
      "https://contracts.test/v5/tenants/local/applications/deployment-test/environments/test/decision-contracts/demo.interval",
    );
    assert.deepEqual(
      JSON.parse(String(requests[0].init.body)),
      deployedContract,
    );
    assert.deepEqual(result.contracts[0].contract, deployedContract);
    assert.equal(result.contracts[0].deployment.contractDigest, contractDigest);
    assert.deepEqual(JSON.parse(JSON.stringify(result.runtimeConfig)), {
      format: "flaggo.runtime-config/v2",
      authority,
      services,
      bindings: {
        "demo.interval": { contractDigest },
      },
    });
    assert.equal(Object.isFrozen(result.runtimeConfig), true);
    assert.equal(Object.getPrototypeOf(result.runtimeConfig.bindings), null);
  } finally {
    await rm(files.directory, { recursive: true, force: true });
  }
});

test("deployment pins A and B independently, sharing T1 without reading latest or writing intent", async (t) => {
  const directory = await mkdtemp(join(tmpdir(), "flaggo-releases-"));
  t.after(() => rm(directory, { recursive: true, force: true }));
  const load = async (name) => JSON.parse(await readFile(
    new URL(`../../../contracts/fixtures/${name}.json`, import.meta.url), "utf8",
  ));
  const [app, r1, r2] = await Promise.all([
    load("telemetry-v2/application"),
    load("management-v5/binding-r1"),
    load("management-v5/binding-r2"),
  ]);
  const definitions = { ...app.definitions, R1: r1.definition, R2: r2.definition };
  const manifestPath = join(directory, "flaggo.deploy.json");
  const deployed = new Set();
  async function deploy(release) {
    const contracts = [];
    for (const target of app.releases[release]) {
      const definition = definitions[target];
      const file = `${definition.name}.decision-contract.json`;
      await writeFile(join(directory, file), JSON.stringify(definition));
      contracts.push(file);
    }
    await writeFile(manifestPath, JSON.stringify({ ...r1.request.body, contracts }));
    const { runtimeConfig } = await deployContracts({
      manifestPath,
      services: r1.expected.body.services,
      fetch: async (url, init) => {
        const body = JSON.parse(init.body);
        const target = app.releases[release].find((key) => definitions[key].name === body.name);
        assert.equal(init.method, "PUT");
        assert.equal(url, `http://127.0.0.1:5101/v5/tenants/local/applications/sender/environments/test/decision-contracts/${body.name}`);
        assert.deepEqual(body, { ...definitions[target], authority: app.authority });
        const status = deployed.has(target) ? 200 : 201;
        deployed.add(target);
        return Response.json({
          name: body.name,
          contractDigest: app.targets[target].contractDigest,
          activeExecutableDigest: executableDigest,
          acceptedAt: "2026-12-01T01:00:00Z",
          status: "ready",
          contract: body,
        }, { status });
      },
    });
    return runtimeConfig.bindings;
  }
  const a = await deploy("A");
  const b = await deploy("B");
  const timeoutMs = { contractDigest: app.targets.T1.contractDigest };
  assert.deepEqual({ ...a }, { ...r1.expected.body.bindings, timeoutMs });
  assert.deepEqual({ ...b }, {
    ...r2.expected.body.bindings, timeoutMs,
    concurrency: { contractDigest: app.targets.C1.contractDigest },
  });
});

test("invalid definitions anywhere in a release fail before its first PUT", async (t) => {
  const files = await fixture();
  t.after(() => rm(files.directory, { recursive: true, force: true }));
  const manifest = JSON.parse(await readFile(files.manifestPath, "utf8"));
  const second = "second.decision-contract.json";
  manifest.contracts.push(second);
  await writeFile(files.manifestPath, JSON.stringify(manifest));
  const oversized = {
    ...contract.result,
    schema: { ...contract.result.schema, description: "x".repeat(16_385) },
  };
  const fetch = t.mock.fn();
  for (const extra of [{ authority }, { learning: {} }, { objective: "Reduce latency" }, { result: oversized }]) {
    await writeFile(join(files.directory, second), JSON.stringify({ ...contract, name: "second", ...extra }));
    await assert.rejects(deployContracts({
      manifestPath: files.manifestPath,
      services,
      fetch,
    }), InvalidContractInputError);
    assert.equal(fetch.mock.callCount(), 0);
  }
});

test("deployment requires the filename to match contract.name", async () => {
  const files = await fixture("wrong-name.decision-contract.json");
  let requestCount = 0;
  try {
    await assert.rejects(
      () => deployContracts({
        manifestPath: files.manifestPath,
        services,
        fetch: async () => {
          requestCount += 1;
          throw new Error("Unexpected request.");
        },
      }),
      /must be named 'demo\.interval\.decision-contract\.json'/u,
    );
    assert.equal(requestCount, 0);
  } finally {
    await rm(files.directory, { recursive: true, force: true });
  }
});

test("deployment rejects unusable service URLs before the first PUT", async () => {
  const files = await fixture();
  let requestCount = 0;
  const invalidUrls = [
    "https://decisions.test?",
    "https://decisions.test#",
    "https://decisions.test:0",
    "https://decisions.test:65536",
    `https://decisions.test/${"x".repeat(2_048)}`,
  ];
  try {
    for (const decisionServiceUrl of invalidUrls) {
      await assert.rejects(
        () => deployContracts({
          manifestPath: files.manifestPath,
          services: {
            ...services,
            decisionServiceUrl,
          },
          fetch: async () => {
            requestCount += 1;
            throw new Error("Unexpected request.");
          },
        }),
        InvalidFlaggoInputError,
      );
    }
    assert.equal(requestCount, 0);
  } finally {
    await rm(files.directory, { recursive: true, force: true });
  }
});
