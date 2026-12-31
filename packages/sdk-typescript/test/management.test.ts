import { describe, expect, it, vi } from "vitest";

import catalog from "../../../contracts/fixtures/management-v5/catalog.json" with { type: "json" };
import denied from "../../../contracts/fixtures/management-v5/objective-denied.json" with { type: "json" };
import {
  bindDecisionContract,
  createContractClient,
  FlaggoHttpError,
  InvalidFlaggoInputError,
  InvalidServerResponseError,
  type DecisionContract,
  type FetchLike,
} from "../src/management/index.js";

const contractDigest =
  "sha256:0000000000000000000000000000000000000000000000000000000000000000";
const executableDigest =
  "sha256:1111111111111111111111111111111111111111111111111111111111111111";
const contractDefinition = {
  name: "worker.batchSize",
  expression_syntax: "flaggo.cel/v1",
  attributes: [
    {
      name: "pressure",
      schema: { type: "number", minimum: 0, maximum: 1 },
    },
  ],
  result: {
    schema: { type: "integer", minimum: 1, maximum: 10 },
    default: 3,
  },
} as const;
const contract = bindDecisionContract(contractDefinition, {
  tenant: "local",
  application: "worker",
  environment: "test",
}) satisfies DecisionContract<number>;

const version = {
  name: contract.name,
  contractDigest,
  status: "ready",
  acceptedAt: "2026-08-01T12:00:00Z",
  activeExecutableDigest: executableDigest,
  contract,
} as const;

function response(
  status: number,
  body: unknown,
  extraHeaders?: HeadersInit,
): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: {
      "Content-Type": status >= 400
        ? "application/problem+json"
        : "application/json",
      ...Object.fromEntries(new Headers(extraHeaders)),
    },
  });
}

describe("v5 scoped Contract Service client", () => {
  it("reads, replaces verbatim and explicitly clears intent without treating denial as absence", async () => {
    const owner = { declaration: "  Reduce wait time.\n" };
    const absent = { declaration: null };
    const fetch = vi.fn<FetchLike>()
      .mockResolvedValueOnce(response(200, absent))
      .mockResolvedValueOnce(response(200, owner))
      .mockResolvedValueOnce(response(200, absent))
      .mockResolvedValueOnce(response(denied.expected.status, denied.expected.body));
    const client = createContractClient({ baseUrl: "https://contracts.test", authority: contract.authority, fetch });
    expect((await client.getObjective()).value).toEqual(absent);
    expect((await client.putObjective(owner)).value).toEqual(owner);
    expect((await client.putObjective(absent)).value).toEqual(absent);
    await expect(client.getObjective()).rejects.toMatchObject({ response: { status: 403 } });
    const path = "https://contracts.test/v5/tenants/local/applications/worker/environments/test/objective";
    expect(fetch.mock.calls.map(([url, init]) => [url, init?.method, init?.body])).toEqual([
      [path, "GET", undefined],
      [path, "PUT", JSON.stringify(owner)],
      [path, "PUT", JSON.stringify(absent)],
      [path, "GET", undefined],
    ]);
  });

  it("round-trips long owner intent verbatim while bounding the serialized document", async () => {
    const owner = { declaration: "x".repeat(17_000) };
    const fetch = vi.fn<FetchLike>(async () => response(200, owner));
    const client = createContractClient({
      baseUrl: "https://contracts.test", authority: contract.authority, fetch,
    });
    const read = await client.getObjective();
    expect((await client.putObjective(read.value)).value).toEqual(owner);
    expect(fetch.mock.calls[1]?.[1]?.body).toBe(JSON.stringify(owner));

    await expect(client.putObjective({ declaration: "x" + "\n".repeat(131_072) }))
      .rejects.toBeInstanceOf(InvalidFlaggoInputError);
    expect(fetch).toHaveBeenCalledTimes(2);
  });

  it("rejects malformed intent, conflicting acknowledgments and blind write retries", async () => {
    const fetch = vi.fn<FetchLike>()
      .mockResolvedValueOnce(response(200, {}))
      .mockResolvedValueOnce(response(200, { declaration: null }))
      .mockResolvedValueOnce(response(503, { status: 503 }));
    const client = createContractClient({
      baseUrl: "https://contracts.test", authority: contract.authority, fetch,
      retry: { maxAttempts: 2, baseDelayMs: 0 },
    });
    for (const invalid of [undefined, {}, { declaration: " \t" }, { declaration: null, goal: "other" }]) {
      await expect(client.putObjective(invalid as never)).rejects.toBeInstanceOf(InvalidFlaggoInputError);
    }
    expect(fetch).not.toHaveBeenCalled();
    await expect(client.getObjective()).rejects.toBeInstanceOf(InvalidServerResponseError);
    await expect(client.putObjective({ declaration: "Improve latency" }))
      .rejects.toBeInstanceOf(InvalidServerResponseError);
    await expect(client.putObjective({ declaration: null })).rejects.toBeInstanceOf(FlaggoHttpError);
    expect(fetch).toHaveBeenCalledTimes(3);
  });

  it("pages both accepted digests of one name and rejects ambiguous serving identities", async () => {
    const { versions } = catalog.expected.body;
    const fetch = vi.fn<FetchLike>()
      .mockResolvedValueOnce(response(200, { versions: versions.slice(0, 1), nextCursor: "next/page+" }))
      .mockResolvedValueOnce(response(200, { versions: versions.slice(1), nextCursor: null }))
      .mockResolvedValueOnce(response(200, {
        versions: [versions[0], { ...versions[0], activeExecutableDigest: executableDigest }],
        nextCursor: null,
      }));
    const client = createContractClient({
      baseUrl: "https://contracts.test",
      authority: { ...contract.authority, application: "sender" },
      fetch,
    });
    await expect(client.getVersionCatalog({ limit: 201 })).rejects.toBeInstanceOf(InvalidFlaggoInputError);
    await expect(client.getVersionCatalog({ cursor: "" })).rejects.toBeInstanceOf(InvalidFlaggoInputError);
    const first = (await client.getVersionCatalog({ limit: 1 })).value;
    const last = (await client.getVersionCatalog({ limit: 1, cursor: first.nextCursor! })).value;
    expect([...first.versions, ...last.versions]).toEqual(versions);
    expect(last.nextCursor).toBeNull();
    expect(fetch.mock.calls[1]?.[0]).toBe(`https://contracts.test${catalog.request.path}?limit=1&cursor=next%2Fpage%2B`);
    await expect(client.getVersionCatalog()).rejects.toBeInstanceOf(InvalidServerResponseError);
  });

  it("validates a complete contract without deploying it", async () => {
    const fetch = vi.fn<FetchLike>(async () => response(200, {
      status: "valid",
      contractDigest,
      issues: [],
    }));
    const client = createContractClient({
      baseUrl: "https://contracts.test/",
      authority: contract.authority,
      fetch,
    });

    await expect(client.validate(contract, {
      correlationId: "validation-1",
    })).resolves.toEqual({
      value: {
        status: "valid",
        contractDigest,
        issues: [],
      },
      metadata: { status: 200 },
    });

    const [url, init] = fetch.mock.calls[0]!;
    expect(String(url)).toBe(
      "https://contracts.test/v5/tenants/local/applications/worker/environments/test/decision-contracts/worker.batchSize/validate",
    );
    expect(init?.method).toBe("POST");
    expect(JSON.parse(String(init?.body))).toEqual(contract);
    expect(new Headers(init?.headers).get("X-Flaggo-Correlation-Id"))
      .toBe("validation-1");
    expect(new Headers(init?.headers).get("Authorization"))
      .toBeNull();
  });

  it("deploys a ready version and exposes response metadata", async () => {
    const location =
      `/v5/tenants/local/applications/worker/environments/test/decision-contracts/${contract.name}/versions/${contractDigest}`;
    const fetch = vi.fn<FetchLike>(async () => response(201, version, {
      Location: location,
      "X-Flaggo-Correlation-Id": "deployment-1",
    }));
    const client = createContractClient({
      baseUrl: "https://contracts.test",
      authority: contract.authority,
      fetch,
    });

    await expect(client.deploy(contract)).resolves.toEqual({
      value: version,
      metadata: {
        status: 201,
        location,
        correlationId: "deployment-1",
      },
    });
  });

  it("reads current, exact, and paginated versions", async () => {
    const fetch = vi.fn<FetchLike>()
      .mockResolvedValueOnce(response(200, version))
      .mockResolvedValueOnce(response(200, version))
      .mockResolvedValueOnce(response(200, {
        name: contract.name,
        currentContractDigest: contractDigest,
        versions: [{
          contractDigest,
          status: "ready",
          acceptedAt: version.acceptedAt,
          activeExecutableDigest: executableDigest,
        }],
        nextCursor: null,
      }));
    const client = createContractClient({
      baseUrl: "https://contracts.test",
      authority: contract.authority,
      fetch,
    });

    await expect(client.getCurrent<number>(contract.name))
      .resolves.toMatchObject({ value: version });
    await expect(client.getVersion<number>(contract.name, contractDigest))
      .resolves.toMatchObject({ value: version });
    await expect(client.listVersions(
      contract.name,
      { limit: 10, cursor: "next/page" },
    )).resolves.toMatchObject({
      value: { currentContractDigest: contractDigest },
    });

    expect(String(fetch.mock.calls[1]![0])).toContain(
      `/versions/${encodeURIComponent(contractDigest)}`,
    );
    expect(String(fetch.mock.calls[2]![0])).toMatch(
      /\/versions\?limit=10&cursor=next%2Fpage$/u,
    );
  });

  it("surfaces standard Problem Details and response headers", async () => {
    const problem = {
      type: "https://flaggo.dev/problems/invalid-decision-contract",
      title: "Invalid decision contract",
      status: 422,
      detail: "The decision contract failed semantic validation.",
    };
    const fetch = vi.fn<FetchLike>(async () => response(
      422,
      problem,
      {
        "X-Flaggo-Correlation-Id": "server-correlation",
        "Retry-After": "1",
      },
    ));
    const client = createContractClient({
      baseUrl: "https://contracts.test",
      authority: contract.authority,
      fetch,
    });

    await expect(client.deploy(contract)).rejects.toMatchObject({
      problem,
      response: {
        status: 422,
        correlationId: "server-correlation",
        retryAfterSeconds: 1,
      },
    });
    await expect(client.deploy(contract)).rejects.toBeInstanceOf(FlaggoHttpError);
  });

  it("rejects malformed local contracts before transport", async () => {
    const fetch = vi.fn<FetchLike>();
    const client = createContractClient({
      baseUrl: "https://contracts.test",
      authority: contract.authority,
      fetch,
    });

    await expect(client.deploy({
      ...contract,
      attributes: [{ name: "_reserved", schema: { type: "number" } }],
    } as never)).rejects.toBeInstanceOf(InvalidFlaggoInputError);
    await expect(client.deploy(contractDefinition as never))
      .rejects.toBeInstanceOf(InvalidFlaggoInputError);
    await expect(client.validate({ ...contract, learning: {} } as never))
      .rejects.toBeInstanceOf(InvalidFlaggoInputError);
    expect(fetch).not.toHaveBeenCalled();
  });

  it("rejects invalid route identities and malformed responses", async () => {
    const fetch = vi.fn<FetchLike>(async () => response(200, {
      ...version,
      contractDigest: executableDigest,
    }));
    const client = createContractClient({
      baseUrl: "https://contracts.test",
      authority: contract.authority,
      fetch,
    });

    await expect(client.getCurrent("invalid/name"))
      .rejects.toBeInstanceOf(InvalidFlaggoInputError);
    await expect(client.getVersion(contract.name, "sha256:bad"))
      .rejects.toBeInstanceOf(InvalidFlaggoInputError);
    await expect(client.getVersion(contract.name, contractDigest))
      .rejects.toBeInstanceOf(InvalidServerResponseError);
  });

  it("rejects a Problem Details status that conflicts with HTTP", async () => {
    const fetch = vi.fn<FetchLike>(async () => response(404, {
      type: "https://flaggo.dev/problems/contract-version-not-found",
      status: 409,
      traceId: "trace-1",
    }));
    const client = createContractClient({
      baseUrl: "https://contracts.test",
      authority: contract.authority,
      fetch,
    });

    await expect(client.getCurrent(contract.name))
      .rejects.toBeInstanceOf(InvalidServerResponseError);
  });

  it("requires explicit scope and rejects route/body or response scope disagreement", async () => {
    const fetch = vi.fn<FetchLike>();
    expect(() => createContractClient({ baseUrl: "https://contracts.test", fetch } as never))
      .toThrow(InvalidFlaggoInputError);
    const client = createContractClient({
      baseUrl: "https://contracts.test",
      authority: contract.authority,
      fetch,
    });
    for (const component of ["tenant", "application", "environment"] as const) {
      const authority = { ...contract.authority, [component]: "foreign" };
      await expect(client.deploy({ ...contract, authority }))
        .rejects.toBeInstanceOf(InvalidFlaggoInputError);
      expect(fetch).not.toHaveBeenCalled();
      fetch.mockResolvedValueOnce(response(200, {
        ...version, contract: { ...contract, authority },
      }));
      await expect(client.getCurrent(contract.name))
        .rejects.toBeInstanceOf(InvalidServerResponseError);
      fetch.mockClear();
    }
  });
});
