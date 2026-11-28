import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { createServer } from "node:http";
import { readFile, rm } from "node:fs/promises";
import { dirname, resolve } from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";
import { gzipSync } from "node:zlib";
import { diag, DiagConsoleLogger, DiagLogLevel } from "@opentelemetry/api";
import { createDecisionClient } from "@flaggo/sdk/runtime";
import { resourceScopePath } from "@flaggo/sdk/configuration";
import { createContractClient } from "@flaggo/sdk/management";

import {
  createHostLifecycle,
  installSignalHandlers,
  parseMaterializationHealth,
  runWithCleanup,
} from "./host-process.mjs";
import { deployTetrisContract } from "./deploy-contract.mjs";
import { startLocalFlaggoHosts } from "./local-flaggo.mjs";
import { analysisInferenceEnvironment } from "./analysis-inference.mjs";
import { parseIntegrationArguments } from "./integration-options.mjs";
import { createCandidateObserver } from "./analysis-acceptance.mjs";

const exampleDirectory = dirname(fileURLToPath(import.meta.url));
diag.setLogger(new DiagConsoleLogger(), DiagLogLevel.ERROR);
const repositoryRoot = resolve(exampleDirectory, "../..");
const execFileAsync = promisify(execFile);
const { analysisMode } = parseIntegrationArguments(process.argv.slice(2));
const analysisEnabled = analysisMode !== undefined;
const runDirectory = resolve(
  repositoryRoot,
  ".flaggo",
  `t-${process.pid}-${Date.now()}`,
);

async function runIntegration(lifecycle) {
  const hosts = await startLocalFlaggoHosts({
    lifecycle,
    repositoryRoot,
    exampleDirectory,
    runDirectory,
    analysisMode,
  });
  const initialInbox = await readRawOtlpInboxHealth(hosts);
  assert.equal(initialInbox.retainedBatchCount, 0);
  assert.equal(initialInbox.retainedPayloadBytes, 0);
  const conformanceInbox = await assertLiveOtlpTransportConformance({
    hosts,
    initial: initialInbox,
  });
  const proxy = await startRecordingProxy(hosts.otelIngestionUrl);
  lifecycle.trackHost(proxy);
  const services = {
    contractServiceUrl: hosts.contractUrl,
    decisionServiceUrl: hosts.decisionUrl,
    otlpIngestionUrl: proxy.url,
  };
  const defaultDecision = await verifyDefaultActivation(hosts, services, lifecycle.signal);
  const deployed = await deployTetrisContract({
    exampleDirectory,
    services,
    fetch: hosts.fetch,
    signal: lifecycle.signal,
  });
  const {
    host: materializer,
    startup: materializerStartup,
  } = await hosts.startEvidenceMaterializer();
  assert.equal(materializerStartup.activeRoutes, 4);
  assert.equal(materializerStartup.currentContracts, 1);
  assert.deepEqual(materializerStartup.evidenceStore, {
    conflictCount: 0,
    diagnosticCount: 0,
    hasCachedCatalog: true,
    observationCount: 0,
    provenanceCount: 0,
  });
  assertMaterializationHealth(materializerStartup.materialization);
  assert.equal(materializerStartup.materialization.checkpointBatchId, null);
  assert.equal(materializerStartup.materialization.pendingBatchCount, 6);
  assert.equal(
    materializerStartup.materialization.newestEvidenceObservedAtUnixNano,
    null,
  );
  assert.equal(
    materializerStartup.materialization.evidenceFreshnessMilliseconds,
    null,
  );
  const capturedDecisions = [];
  const forwardingFetch = async (input, init) => {
    const isDecision = String(input).includes("/decisions");
    const request = isDecision
      ? JSON.parse(String(init?.body))
      : undefined;
    const response = await hosts.fetch(input, init);
    if (request !== undefined) {
      capturedDecisions.push({
        request,
        response: await response.clone().json(),
      });
    }
    return response;
  };

  const [
    { adaptiveDemoProtocol, scenarioPieceSource, seededRandom },
    { runAutonomousTetrisSession },
    { createExperienceRecorder, TetrisExperience },
    { createFlaggoDropIntervalProvider },
    { SequencePieceSource },
    { TetrisTelemetryProviders },
    { TetrisSession },
  ] = await Promise.all([
    import("./dist/flaggo/adaptive-protocol.js"),
    import("./dist/flaggo/autonomous-session.js"),
    import("./dist/flaggo/experience.js"),
    import("./dist/flaggo/flaggo-provider.js"),
    import("./dist/flaggo/game.js"),
    import("./dist/flaggo/otel.js"),
    import("./dist/flaggo/session.js"),
  ]);
  const telemetry = new TetrisTelemetryProviders({
    capture: true,
    runtimeConfig: deployed.runtimeConfig,
  });
  const recordExperience = createExperienceRecorder(telemetry.getMeter("tetris.experience"));
  const episodes = [];
  const expectedSessionIds = ["tetris-e2e-fast", "tetris-e2e-slow", "tetris-e2e-lifecycle"];

  async function playEpisode({ sessionId, seed, dataset, random }) {
    let state;
    let clock = 0;
    let policyDecisions = 0;
    const experience = new TetrisExperience(
      { dataset, origin: "greedy", clock: "virtual" }, recordExperience);
    const provider = createFlaggoDropIntervalProvider({
      runtimeConfig: deployed.runtimeConfig,
      fetch: forwardingFetch,
      telemetry: telemetry.policyInstrumentation,
      experience,
      state: () => {
        assert.ok(state, "Observe the autonomous session before deciding.");
        return state;
      },
      now: () => clock,
      random,
    });
    const result = await runAutonomousTetrisSession({
      sessionId,
      durationMs: adaptiveDemoProtocol.durationMs,
      reactionDelayMs: adaptiveDemoProtocol.reactionDelayMs,
      commandIntervalMs: adaptiveDemoProtocol.commandIntervalMs,
      pieceSource: scenarioPieceSource(seed),
      instrumentation: telemetry.sessionInstrumentation,
      provider,
      signal: lifecycle.signal,
      onState(value, now, transition) {
        state = value;
        clock = now;
        experience.observe(value, now, transition);
        if (transition?.operation === "refresh-policy") {
          assert.equal(value.dropInterval.source, "flaggo", value.dropInterval.status);
          assert.equal(value.pendingDropInterval, undefined);
          policyDecisions += 1;
        }
      },
    });
    const totals = experience.totals();
    assert.equal(totals.activePlayMs, result.elapsedMs);
    assert.equal(totals.linesCleared, result.state.lines);
    assert.equal(totals.gameOvers, result.state.gameOver ? 1 : 0);
    assert.ok(result.piecesLocked > 0);
    experience.completeEpisode();
    episodes.push({
      sessionId,
      dataset,
      totals,
      policyDecisions,
      intervalMs: result.state.dropInterval.intervalMs,
      piecesLocked: result.piecesLocked,
      hardDrops: result.hardDrops,
    });
  }

  const lifecycleClock = deterministicClock();
  const lifecycleSession = new TetrisSession({
    game: {
      pieceSource: new SequencePieceSource(["O"]),
      sessionId: "tetris-e2e-lifecycle",
    },
    instrumentation: telemetry.sessionInstrumentation,
    now: lifecycleClock.now,
    fallbackIntervalMs: 800,
  });
  let telemetrySummary;
  try {
    await playEpisode({
      sessionId: "tetris-e2e-fast", seed: 11, dataset: "evaluation", random: () => 0.25,
    });
    await playEpisode({
      sessionId: "tetris-e2e-slow", seed: 29, dataset: "evaluation", random: () => 0.75,
    });
    assert.equal(episodes[0].intervalMs, 200);
    assert.equal(episodes[1].intervalMs, 1_000);

    lifecycleSession.dispatch("pause");
    lifecycleSession.dispatch("resume");
    lifecycleSession.dispatch("restart");
    moveHorizontally(lifecycleSession, -4);
    for (let failure = 0; failure < 3; failure += 1) {
      assert.equal(lifecycleSession.dispatch("move-left").update.recoveryFailureRecorded, true);
    }
    lifecycleSession.dispatch("restart");
    for (const horizontalOffset of [-4, -2, 0, 2, 4]) {
      moveHorizontally(lifecycleSession, horizontalOffset);
      lifecycleClock.advance(200);
      lifecycleSession.dispatch("hard-drop");
    }
    assert.equal(lifecycleSession.snapshot().lines, 2);

    if (analysisEnabled) {
      for (const seed of adaptiveDemoProtocol.trainingSeeds) {
        const sessionId = `tetris-training-${seed}`;
        await playEpisode({
          sessionId, seed, dataset: "training", random: seededRandom(seed ^ 0x5F3759DF),
        });
        expectedSessionIds.push(sessionId);
      }
    }

    lifecycleSession.close();
    await telemetry.forceFlush();
    telemetrySummary = assertTelemetry({
      telemetry,
      proxy,
      expectedPolicyDecisions: episodes.reduce((sum, episode) => sum + episode.policyDecisions, 0),
      expectedSessionIds,
      expectedEvidenceSessions: episodes.map((episode) => episode.sessionId),
    });
  } finally {
    lifecycleSession.close();
    await telemetry.shutdown();
  }
  const storedInbox = await assertRawOtlpInboxStorage({
    initial: conformanceInbox,
    hosts,
    requests: proxy.requests,
  });
  const materializedEvidence = await waitForEvidenceMaterialization({
    expectedBatches: storedInbox.retainedBatchCount,
    host: materializer,
    signal: lifecycle.signal,
  });

  const expectedPolicyDecisions = episodes.reduce((sum, episode) => sum + episode.policyDecisions, 0);
  assert.equal(capturedDecisions.length, expectedPolicyDecisions);
  assert.ok(expectedPolicyDecisions > 4);
  const fastDecision = capturedDecisions.find((decision) =>
    decision.response.evaluation.rule === "explore-fast-gravity");
  const slowDecision = capturedDecisions.find((decision) =>
    decision.response.evaluation.rule === "explore-slow-gravity");
  assert.ok(fastDecision);
  assert.ok(slowDecision);
  const exposureIds = new Set();
  for (const decision of capturedDecisions) {
    assert.deepEqual(Object.keys(decision.request), ["attributes"]);
    const attributes = decision.request.attributes;
    assert.deepEqual(Object.keys(attributes).sort(), [
      "_random", "active_play_ms_5s", "board_pressure_max_5s", "board_pressure_mean_5s",
      "challenge_balance_5s", "current_drop_interval_ms", "exposure_id",
      "game_over_count_5s", "hard_drop_ratio_5s", "lines_cleared_5s",
      "pieces_locked_5s", "placement_time_mean_ms_5s", "session_id",
    ]);
    assert.equal(typeof attributes._random, "number");
    assert.equal(exposureIds.has(attributes.exposure_id), false);
    exposureIds.add(attributes.exposure_id);
    const noObservations = attributes.active_play_ms_5s === 0 || attributes.pieces_locked_5s === 0;
    assert.equal(decision.response.result, noObservations
      ? attributes.current_drop_interval_ms : attributes._random < 0.5 ? 200 : 1_000);
    assert.deepEqual(decision.response.evaluation, {
      source: "rule",
      rule: noObservations ? "retain-current-without-observations"
        : attributes._random < 0.5 ? "explore-fast-gravity" : "explore-slow-gravity",
    });
    assert.equal(
      decision.response.contractDigest,
      deployed.deployment.contractDigest,
    );
    assert.equal(
      decision.response.executableDigest,
      deployed.deployment.activeExecutableDigest,
    );
    assertNoRetiredRuntimeFields(decision.request);
    assertNoRetiredRuntimeFields(decision.response);
  }

  const restSlow = await postDecisionRest({
    authority: hosts.authority,
    fetch: hosts.fetch,
    decisionUrl: hosts.decisionUrl,
    contractName: deployed.contract.name,
    contractDigest: deployed.deployment.contractDigest,
    attributes: slowDecision.request.attributes,
    signal: lifecycle.signal,
  });
  const restFast = await postDecisionRest({
    authority: hosts.authority,
    fetch: hosts.fetch,
    decisionUrl: hosts.decisionUrl,
    contractName: deployed.contract.name,
    contractDigest: deployed.deployment.contractDigest,
    attributes: fastDecision.request.attributes,
    signal: lifecycle.signal,
  });
  assertEquivalentDecision(restSlow, slowDecision.response);
  assertEquivalentDecision(restFast, fastDecision.response);

  const analysis = analysisEnabled
    ? await runAsyncAnalysisActivationCheck({
      activeExecutableDigest: deployed.deployment.activeExecutableDigest,
      attributes: slowDecision.request.attributes,
      contractDigest: deployed.deployment.contractDigest,
      contractName: deployed.contract.name,
      hosts,
      lifecycle,
      runtimeConfig: deployed.runtimeConfig,
    })
    : undefined;

  await materializer.stop();
  await hosts.decision.stop();
  await assert.rejects(() =>
    postDecisionRest({
      authority: hosts.authority,
      fetch: hosts.fetch,
      decisionUrl: hosts.decisionUrl,
      contractName: deployed.contract.name,
      contractDigest: deployed.deployment.contractDigest,
      attributes: slowDecision.request.attributes,
      signal: lifecycle.signal,
    })
  );
  await hosts.contract.stop();
  await hosts.otelIngestion.stop();
  await assertPersistedTetrisEvidence({
    expectations: { decisionCount: expectedPolicyDecisions, episodes },
    contractDigest: deployed.deployment.contractDigest,
    databaseUrl: hosts.databaseUrl,
    executableDigest: deployed.deployment.activeExecutableDigest,
    signal: lifecycle.signal,
  });

  const restartedHosts = await startLocalFlaggoHosts({
    lifecycle,
    repositoryRoot,
    exampleDirectory,
    runDirectory,
    analysisMode,
  });
  const reopenedInbox = await readRawOtlpInboxHealth(restartedHosts);
  assert.equal(
    reopenedInbox.retainedBatchCount,
    storedInbox.retainedBatchCount,
  );
  assert.equal(
    reopenedInbox.retainedPayloadBytes,
    storedInbox.retainedPayloadBytes,
  );
  const {
    startup: reopenedEvidence,
  } = await restartedHosts.startEvidenceMaterializer();
  assert.equal(reopenedEvidence.activeRoutes, materializerStartup.activeRoutes);
  assert.equal(
    reopenedEvidence.currentContracts,
    materializerStartup.currentContracts,
  );
  assert.deepEqual(reopenedEvidence.evidenceStore, {
    conflictCount:
      materializerStartup.evidenceStore.conflictCount
      + materializedEvidence.conflictsCreated,
    diagnosticCount:
      materializerStartup.evidenceStore.diagnosticCount
      + materializedEvidence.diagnosticsCreated,
    hasCachedCatalog: true,
    observationCount:
      materializerStartup.evidenceStore.observationCount
      + materializedEvidence.observationsCreated,
    provenanceCount:
      materializerStartup.evidenceStore.provenanceCount
      + materializedEvidence.provenanceCreated,
  });
  assertMaterializationHealth(reopenedEvidence.materialization);
  assert.equal(
    reopenedEvidence.materialization.checkpointBatchId,
    storedInbox.retainedBatchCount,
  );
  assert.equal(reopenedEvidence.materialization.pendingBatchCount, 0);
  assert.match(
    reopenedEvidence.materialization.newestEvidenceObservedAtUnixNano,
    /^\d+$/u,
  );
  assert.ok(
    Number.isSafeInteger(
      reopenedEvidence.materialization.evidenceFreshnessMilliseconds,
    ),
  );
  const restartedDecision = await postDecisionRest({
    authority: restartedHosts.authority,
    fetch: restartedHosts.fetch,
    decisionUrl: restartedHosts.decisionUrl,
    contractName: deployed.contract.name,
    contractDigest: deployed.deployment.contractDigest,
    attributes: slowDecision.request.attributes,
    signal: lifecycle.signal,
  });
  assertEquivalentDecision(restartedDecision, analysis?.decisionAfterActivation ?? slowDecision.response);
  const restartedSdkDecision = await decideWithSdk({
    runtimeConfig: {
      ...deployed.runtimeConfig,
      services: {
        ...deployed.runtimeConfig.services,
        contractServiceUrl: restartedHosts.contractUrl,
        decisionServiceUrl: restartedHosts.decisionUrl,
        otlpIngestionUrl: restartedHosts.otelIngestionUrl,
      },
    },
    fetch: restartedHosts.fetch,
    contractName: deployed.contract.name,
    attributes: slowDecision.request.attributes,
  });
  assertEquivalentDecision(restartedSdkDecision, restartedDecision);
  const reopenedExecutable = await readActiveExecutable({
    hosts: restartedHosts,
    contractName: deployed.contract.name,
    contractDigest: deployed.deployment.contractDigest,
  });
  assert.equal(reopenedExecutable.executableDigest, restartedDecision.executableDigest);
  assert.equal(reopenedExecutable.lifecycleState, "active");
  if (analysis !== undefined) {
    assert.deepEqual(reopenedExecutable.provenance, analysis.provenance);
    assert.equal(reopenedExecutable.stateVersion, analysis.stateVersion);
    assert.equal(reopenedExecutable.createdAt, analysis.createdAt);
    assert.equal(reopenedExecutable.activatedAt, analysis.activatedAt);
  }

  process.stdout.write(`${JSON.stringify({
    status: "passed",
    coreImplementation: "rust",
    analysisMode: analysisMode ?? "disabled",
    defaultDecision,
    contractDigest: deployed.deployment.contractDigest,
    executableDigest: deployed.deployment.activeExecutableDigest,
    headlessSessions: episodes,
    telemetry: telemetrySummary,
    rawOtlpInbox: {
      liveTransportConformance: true,
      retainedBatches: storedInbox.retainedBatchCount,
      retainedPayloadBytes: storedInbox.retainedPayloadBytes,
      survivedRestart: true,
    },
    evidenceStore: {
      ...reopenedEvidence.evidenceStore,
      batchesMaterialized: materializedEvidence.batchesRead,
      duplicateObservations: materializedEvidence.duplicateObservations,
      semanticValidation: true,
      survivedRestart: true,
    },
    materialization: reopenedEvidence.materialization,
    restParity: {
      fast: restFast.result,
      slow: restSlow.result,
    },
    ...(analysis === undefined ? {} : { asyncAnalysis: analysis }),
    restartPersistence: {
      result: restartedDecision.result,
      executableDigest: restartedDecision.executableDigest,
      sdkParity: true,
      ...(analysis === undefined ? {} : { activationMetadataPreserved: true }),
    },
    retiredRuntimeFields: "absent",
  }, null, 2)}\n`);
}

async function verifyDefaultActivation(hosts, services, signal) {
  const fixture = JSON.parse(await readFile(resolve(repositoryRoot,
    "contracts/fixtures/management/decision-contract/03-put-ready.json"), "utf8"));
  const contract = fixture.request.body;
  const client = createContractClient({
    baseUrl: hosts.contractUrl, authority: hosts.authority, fetch: hosts.fetch,
  });
  const { value: version, metadata } = await client.deploy(contract, { signal });
  assert.equal(metadata.status, 201);
  assert.equal(version.status, "ready");
  assert.equal(version.contractDigest, fixture.expected.body.contractDigest);
  assert.equal(version.activeExecutableDigest, fixture.expected.body.activeExecutableDigest);
  const defaultDecision = await decideWithSdk({
    runtimeConfig: {
      format: "flaggo.runtime-config/v2", authority: hosts.authority, services,
      bindings: { [contract.name]: { contractDigest: version.contractDigest } },
    },
    fetch: hosts.fetch, contractName: contract.name, attributes: { _random: 0.42 },
  });
  assert.deepEqual(defaultDecision, {
    result: contract.result.default, evaluation: { source: "default" },
    contractDigest: version.contractDigest, executableDigest: version.activeExecutableDigest,
  });
  return defaultDecision;
}

async function runAsyncAnalysisActivationCheck({
  activeExecutableDigest,
  attributes,
  contractDigest,
  contractName,
  hosts,
  lifecycle,
  runtimeConfig,
}) {
  let githubToken = analysisMode === "copilot"
    && (process.env.FLAGGO_ANALYSIS_INFERENCE ?? "github") === "github"
    ? await currentGitHubToken(lifecycle.signal) : undefined;
  const { host } = await hosts.startAsyncAnalysis({ githubToken });
  githubToken = undefined;

  const observer = createCandidateObserver({ allowDraftHandoff: analysisMode === "deterministic" });
  const entry = await host.waitForStructuredLog(
    observer.predicate,
    {
      signal: lifecycle.signal,
      timeoutMilliseconds: 420000,
    },
  );
  assert.equal(entry["flaggo.contract.name"], contractName);
  assert.equal(entry["flaggo.contract.digest"], contractDigest);
  const candidateExecutableDigest = entry["flaggo.candidate.digest"];
  assert.match(candidateExecutableDigest, /^sha256:[0-9a-f]{64}$/u);
  assert.notEqual(candidateExecutableDigest, activeExecutableDigest);
  await host.stop();
  const deadline = Date.now() + 30_000;
  let decisionAfterActivation;
  while (Date.now() < deadline) {
    const decision = await postDecisionRest({
      authority: hosts.authority,
      fetch: hosts.fetch,
      decisionUrl: hosts.decisionUrl,
      contractName,
      contractDigest,
      attributes,
      signal: lifecycle.signal,
    });
    if (decision.executableDigest === candidateExecutableDigest) {
      decisionAfterActivation = decision;
      break;
    }
    await delay(250, undefined, { signal: lifecycle.signal });
  }
  assert.ok(decisionAfterActivation, "The admitted adaptive Candidate must actually activate.");
  const sdkDecision = await decideWithSdk({
    runtimeConfig,
    fetch: hosts.fetch,
    contractName,
    attributes,
  });
  assertEquivalentDecision(sdkDecision, decisionAfterActivation);
  const activated = await readActiveExecutable({
    hosts, contractName, contractDigest,
  });
  assert.equal(activated.executableDigest, candidateExecutableDigest);
  assert.equal(activated.lifecycleState, "active");
  assert.equal(activated.provenance.source, "async-analysis");
  assert.equal(activated.provenance.cycleId, entry["flaggo.analysis.cycle.id"]);
  assert.equal(activated.provenance.attemptId, entry["flaggo.analysis.attempt.id"]);
  assert.match(activated.provenance.workspaceId, /^sha256:[0-9a-f]{64}$/u);
  assert.match(activated.provenance.analysisManifestDigest, /^sha256:[0-9a-f]{64}$/u);
  if (analysisMode === "deterministic") {
    assert.equal(activated.stateVersion, 3);
    assert.equal(decisionAfterActivation.result, 200);
    assert.deepEqual(decisionAfterActivation.evaluation, {
      source: "rule", rule: "learned-low-pressure",
    });
    assert.equal(observer.handoffs.length, 1, "The fixture must independently review one saved draft.");
    const checkpoint = observer.handoffs[0];
    assert.equal(checkpoint["flaggo.analysis.cycle.id"], activated.provenance.cycleId);
    const draftAttempt = checkpoint["flaggo.analysis.attempt.id"];
    const reviewAttempt = activated.provenance.attemptId;
    for (const id of [draftAttempt, reviewAttempt, activated.provenance.cycleId]) {
      assert.match(id, /^[0-9a-f-]{36}$/u);
    }
    assert.notEqual(draftAttempt, reviewAttempt);
    const cycleDirectory = resolve(hosts.paths.asyncAnalysisWorkspace,
      activated.provenance.workspaceId.slice("sha256:".length),
      "cycles", activated.provenance.cycleId);
    const handoff = JSON.parse(await readFile(
      resolve(cycleDirectory, "handoffs", `${draftAttempt}.json`), "utf8"));
    const review = JSON.parse(await readFile(
      resolve(cycleDirectory, "analysis", "attempts", reviewAttempt, "review.json"), "utf8"));
    assert.equal(handoff.contractDigest, contractDigest);
    assert.equal(handoff.cycleId, activated.provenance.cycleId);
    assert.equal(handoff.attemptId, draftAttempt);
    assert.equal(handoff.metadata.outcome, "draftReady");
    assert.equal(review.approved, true);
    assert.equal(review.proposalPath, handoff.metadata.proposalPath);
    assert.equal(review.proposalDigest, handoff.metadata.proposalDigest);
  }
  for (const intervalMs of [200, 800, 1_500]) {
    for (const history of [
      { active_play_ms_5s: 0, pieces_locked_5s: 1 },
      { active_play_ms_5s: 5_000, pieces_locked_5s: 0 },
    ]) {
      const retained = await postDecisionRest({
        authority: hosts.authority,
        fetch: hosts.fetch,
        decisionUrl: hosts.decisionUrl,
        contractName,
        contractDigest,
        attributes: { ...attributes, ...history, current_drop_interval_ms: intervalMs },
        signal: lifecycle.signal,
      });
      assert.equal(retained.executableDigest, candidateExecutableDigest);
      assert.equal(retained.result, intervalMs, "Learning must preserve actual gravity without data.");
    }
  }
  const actionDiagnostics = await assertAnalysisActionDiagnostics(
    hosts.paths.asyncAnalysisLog, entry["flaggo.analysis.cycle.id"],
  );
  return {
    authoredExecutableDigest: activeExecutableDigest,
    activeExecutableDigest: candidateExecutableDigest,
    candidateExecutableDigest,
    candidateActivated: true,
    sdkParity: true,
    provenance: activated.provenance,
    stateVersion: activated.stateVersion,
    createdAt: activated.createdAt,
    activatedAt: activated.activatedAt,
    reviewedDraftCheckpoints: observer.handoffs.length,
    decisionAfterActivation,
    cycleId: entry["flaggo.analysis.cycle.id"],
    actionDiagnostics,
  };
}

async function assertAnalysisActionDiagnostics(logPath, cycleId) {
  const entries = (await readFile(logPath, "utf8"))
    .split(/\r?\n/u)
    .filter((line) => line !== "")
    .map((line) => JSON.parse(line));
  const actions = entries.filter((entry) =>
    ["flaggo.analysis.action.started", "flaggo.analysis.action.completed"]
      .includes(entry["event.name"])
    && entry["flaggo.analysis.cycle.id"] === cycleId);
  assert.ok(actions.length > 0, "The live attempt must expose structured actions.");
  const completed = actions.filter((entry) =>
    entry["event.name"] === "flaggo.analysis.action.completed");
  for (const kind of ["session.start", "session.run", "evidence.sql", "proposal.submit"]) {
    assert.ok(completed.some((entry) => entry["flaggo.analysis.action.kind"] === kind),
      `Missing observed ${kind} completion.`);
  }
  for (const entry of actions) {
    assert.match(entry["flaggo.analysis.action.id"], /^[0-9a-f-]{36}$/u);
    for (const [key, value] of Object.entries(entry)) {
      if (key.startsWith("flaggo.") && typeof value === "string") {
        assert.ok(Buffer.byteLength(value, "utf8") <= 256, `Unbounded attribute ${key}`);
      }
    }
    if (entry["event.name"] === "flaggo.analysis.action.completed") {
      assert.ok(Number.isSafeInteger(entry["flaggo.analysis.action.duration_ms"]));
      assert.ok(entry["flaggo.analysis.action.duration_ms"] >= 0);
    }
  }
  return {
    observations: actions.length,
    completedActions: completed.length,
    kinds: [...new Set(actions.map((entry) => entry["flaggo.analysis.action.kind"]))],
  };
}

async function currentGitHubToken(signal) {
  if (process.env.GH_TOKEN !== undefined || process.env.GITHUB_TOKEN !== undefined) {
    return analysisInferenceEnvironment().GH_TOKEN;
  }
  try {
    const { stdout } = await execFileAsync("gh", ["auth", "token"], {
      encoding: "utf8",
      maxBuffer: 1024 * 1024,
      signal,
      windowsHide: true,
    });
    const token = stdout.trim();
    if (token === "") throw new Error("empty token");
    return token;
  } catch {
    throw new Error(
      "The live Async Analysis integration requires an authenticated "
      + "GitHub CLI. Run 'gh auth login' and retry.",
    );
  }
}

function assertTelemetry({
  telemetry,
  proxy,
  expectedPolicyDecisions,
  expectedSessionIds,
  expectedEvidenceSessions,
}) {
  const events = telemetry.events;
  const eventNames = new Set(events.map((event) => event.eventName));
  for (const expected of [
    "flaggo.decision.received",
    "tetris.drop_interval.selected",
    "tetris.game.paused",
    "tetris.game.restarted",
    "tetris.game.resumed",
    "tetris.game.started",
    "tetris.lines.cleared",
    "tetris.piece.locked",
    "tetris.piece.spawned",
    "tetris.recovery.failed",
  ]) {
    assert.ok(eventNames.has(expected), `missing telemetry event '${expected}'`);
  }
  assert.ok(events.every((event) =>
    event.resource.attributes["service.name"] === "tetris"
    && event.resource.attributes["deployment.environment.name"] === "integration"
    && event.resource.attributes["flaggo.tenant"] === "local"
    && event.resource.attributes["flaggo.application"] === "tetris"
    && event.resource.attributes["flaggo.environment"] === "integration"
  ));
  assert.ok(
    events
      .filter((event) => event.eventName === "tetris.drop_interval.selected")
      .every((event) =>
        !Object.hasOwn(event.attributes, "flaggo.contract.name")
        && !Object.hasOwn(event.attributes, "flaggo.contract.digest")
      ),
  );
  assert.ok(
    events
      .filter((event) => event.eventName?.startsWith("tetris.game.") === true
        || event.eventName?.startsWith("tetris.piece.") === true
        || event.eventName === "tetris.lines.cleared"
        || event.eventName === "tetris.recovery.failed")
      .every((event) => event.instrumentationScope.name === "tetris.engine"),
  );
  assert.ok(
    events
      .filter((event) => event.eventName === "tetris.drop_interval.selected")
      .every((event) => event.instrumentationScope.name === "tetris.policy"),
  );
  assert.ok(
    events
      .filter((event) => event.eventName === "flaggo.decision.received")
      .every((event) => event.instrumentationScope.name === "@flaggo/sdk"),
  );
  assert.ok(events.every((event) =>
    !Object.hasOwn(event.attributes, "tetris.board")
  ));

  const spans = telemetry.spans;
  const commandSpans = spans.filter((span) => span.name === "tetris.command");
  const policySpans = spans.filter((span) =>
    span.name === "tetris.drop_interval.select"
  );
  assert.ok(commandSpans.length > 0);
  assert.equal(policySpans.length, expectedPolicyDecisions);
  assert.ok(commandSpans.every((span) =>
    span.instrumentationScope.name === "tetris.engine"
  ));
  assert.ok(policySpans.every((span) =>
    span.instrumentationScope.name === "tetris.policy"
  ));
  const commandTraceIds = new Set(
    commandSpans.map((span) => span.spanContext().traceId),
  );
  const policyTraceIds = new Set(
    policySpans.map((span) => span.spanContext().traceId),
  );
  assert.ok(
    events
      .filter((event) => event.eventName === "tetris.piece.locked")
      .every((event) =>
        event.spanContext !== undefined
        && commandTraceIds.has(event.spanContext.traceId)
      ),
  );
  assert.ok(
    events
      .filter((event) =>
        event.eventName === "tetris.drop_interval.selected"
        || event.eventName === "flaggo.decision.received"
      )
      .every((event) =>
        event.spanContext !== undefined
        && policyTraceIds.has(event.spanContext.traceId)
      ),
  );

  const metrics = telemetry.metrics.flatMap((resourceMetrics) =>
    resourceMetrics.scopeMetrics.flatMap((scope) =>
      scope.metrics.map((metric) => ({ metric, scope: scope.scope.name }))
    )
  );
  const placement = metric(metrics, "tetris.placement_time");
  const recovery = metric(metrics, "tetris.recovery_failure");
  const score = metric(metrics, "tetris.score");
  assert.equal(placement.scope, "tetris.engine");
  assert.equal(recovery.scope, "tetris.engine");
  assert.equal(score.scope, "tetris.engine");
  assert.deepEqual(
    new Set(
      placement.metric.dataPoints.map(
        (point) => point.attributes["tetris.session.id"],
      ),
    ),
    new Set(expectedSessionIds),
  );
  assert.ok(
    recovery.metric.dataPoints.some((point) =>
      point.attributes["tetris.session.id"] === "tetris-e2e-lifecycle"
    ),
  );
  assert.deepEqual(
    new Set(
      score.metric.dataPoints.map(
        (point) => point.attributes["tetris.session.id"],
      ),
    ),
    new Set(expectedSessionIds),
  );
  for (const name of ["challenge_balance", "lines_cleared", "game_over_count", "active_play_ms"]) {
    const evidence = metric(metrics, `tetris.experience.${name}`);
    assert.equal(evidence.scope, "tetris.experience");
    assert.deepEqual(new Set(evidence.metric.dataPoints.map(
      (point) => point.attributes["tetris.session.id"])), new Set(expectedEvidenceSessions));
    assert.ok(evidence.metric.dataPoints.every((point) =>
      typeof point.attributes["tetris.exposure.id"] === "string"
      && typeof point.attributes["tetris.experience.window.id"] === "string"
      && point.attributes["tetris.experience.clock"] === "virtual"));
  }

  assert.ok(proxy.requests.length >= 3);
  assert.deepEqual(
    new Set(proxy.requests.map((request) => request.path)),
    new Set(["/v1/logs", "/v1/metrics", "/v1/traces"]),
  );
  assert.ok(proxy.requests.every((request) =>
    request.contentType === "application/json"
    && request.status === 200
  ));
  return {
    events: events.length,
    metrics: new Set(
      metrics.map(({ metric: value }) => value.descriptor.name),
    ).size,
    requests: proxy.requests.length,
    spans: spans.length,
  };
}

function metric(metrics, name) {
  const found = metrics.filter(({ metric: candidate }) =>
    candidate.descriptor.name === name
  );
  assert.ok(found.length > 0, `missing metric '${name}'`);
  return found.at(-1);
}

function deterministicClock() {
  let current = 0;
  return {
    now: () => current,
    advance(milliseconds) {
      current += milliseconds;
    },
  };
}

function moveHorizontally(session, offset) {
  const command = offset < 0 ? "move-left" : "move-right";
  for (let count = 0; count < Math.abs(offset); count += 1) {
    assert.equal(session.dispatch(command).changed, true);
  }
}

async function waitForEvidenceMaterialization({
  expectedBatches,
  host,
  signal,
}) {
  assert.ok(expectedBatches > 0);
  let observedBatches = 0;
  await host.waitForStructuredLog(
    (entry) => {
      if (entry["event.name"] !== "flaggo.materializer.page.committed") {
        return false;
      }
      observedBatches += entry["flaggo.materializer.batches_read"];
      return observedBatches >= expectedBatches;
    },
    { signal },
  );

  const entries = host.structuredLogs.filter(
    (entry) => entry["event.name"] === "flaggo.materializer.page.committed",
  );
  const properties = new Map([
    ["batchesRead", "flaggo.materializer.batches_read"],
    ["conflictsCreated", "flaggo.materializer.conflicts_created"],
    ["diagnosticsCreated", "flaggo.materializer.diagnostics_created"],
    [
      "duplicateObservations",
      "flaggo.materializer.duplicate_observations",
    ],
    ["observationsCreated", "flaggo.materializer.observations_created"],
    ["provenanceCreated", "flaggo.materializer.provenance_created"],
  ]);
  const summary = Object.fromEntries(
    [...properties].map(([property, telemetryAttribute]) => [
      property,
      entries.reduce((total, entry) => {
        assert.equal(
          Number.isSafeInteger(entry[telemetryAttribute]),
          true,
        );
        return total + entry[telemetryAttribute];
      }, 0),
    ]),
  );
  assert.equal(summary.batchesRead, expectedBatches);
  assert.ok(summary.observationsCreated > 0);
  assert.equal(summary.provenanceCreated, summary.observationsCreated);
  assert.equal(summary.conflictsCreated, 0);
  assert.equal(summary.diagnosticsCreated, 0);
  assert.equal(summary.duplicateObservations, 0);
  const materialization = parseMaterializationHealth(entries.at(-1));
  assertMaterializationHealth(materialization);
  assert.equal(materialization.checkpointBatchId, expectedBatches);
  assert.equal(materialization.pendingBatchCount, 0);
  assert.match(
    materialization.newestEvidenceObservedAtUnixNano,
    /^\d+$/u,
  );
  assert.ok(
    Number.isSafeInteger(materialization.evidenceFreshnessMilliseconds),
  );
  return { ...summary, materialization };
}

async function assertLiveOtlpTransportConformance({ hosts, initial }) {
  const protobufRequest = Buffer.alloc(0);
  const compressions = [
    {
      contentEncoding: "identity",
      payload: protobufRequest,
    },
    {
      contentEncoding: "gzip",
      payload: gzipSync(protobufRequest),
    },
  ];
  for (const path of ["/v1/logs", "/v1/metrics", "/v1/traces"]) {
    for (const { contentEncoding, payload } of compressions) {
      const response = await hosts.fetch(
        `${hosts.otelIngestionUrl}${path}`,
        {
          method: "POST",
          headers: {
            "content-encoding": contentEncoding,
            "content-type": "application/x-protobuf",
          },
          body: payload,
        },
      );
      const responseBody = Buffer.from(await response.arrayBuffer());
      assert.equal(
        response.status,
        200,
        `${path} ${contentEncoding} returned HTTP ${response.status}`,
      );
      assert.equal(
        response.headers.get("content-type"),
        "application/x-protobuf",
      );
      assert.equal(responseBody.length, 0);
    }
  }

  const stored = await readRawOtlpInboxHealth(hosts);
  assert.equal(stored.retainedBatchCount - initial.retainedBatchCount, 6);
  assert.equal(
    stored.retainedPayloadBytes - initial.retainedPayloadBytes,
    protobufRequest.length * 6,
  );
  return stored;
}

function assertMaterializationHealth(health) {
  assert.equal(typeof health, "object");
  assert.ok(health !== null);
  assert.ok(Number.isSafeInteger(health.pendingBatchCount));
  assert.ok(health.pendingBatchCount >= 0);
  assert.equal(typeof health.observedAt, "string");
  assert.ok(Number.isFinite(Date.parse(health.observedAt)));
  if (health.pendingBatchCount === 0) {
    assert.equal(health.oldestPendingReceivedAt, null);
    assert.equal(health.oldestPendingAgeMilliseconds, null);
    assert.equal(health.newestPendingReceivedAt, null);
  } else {
    assert.equal(typeof health.oldestPendingReceivedAt, "string");
    assert.ok(Number.isFinite(Date.parse(health.oldestPendingReceivedAt)));
    assert.ok(Number.isSafeInteger(health.oldestPendingAgeMilliseconds));
    assert.equal(typeof health.newestPendingReceivedAt, "string");
    assert.ok(Number.isFinite(Date.parse(health.newestPendingReceivedAt)));
  }
}

async function assertPersistedTetrisEvidence({
  expectations,
  contractDigest,
  databaseUrl,
  executableDigest,
  signal,
}) {
  try {
    await execFileAsync(
      "cargo",
      [
        "test",
        "--quiet",
        "--locked",
        "-p",
        "flaggo-evidence-materializer",
        "--test",
        "tetris_evidence_store",
        "persisted_tetris_evidence_is_semantically_correct",
        "--",
        "--exact",
        "--ignored",
      ],
      {
        cwd: repositoryRoot,
        env: {
          ...process.env,
          FLAGGO_TETRIS_CONTRACT_DIGEST: contractDigest,
          FLAGGO_TETRIS_EVIDENCE_DATABASE_URL: databaseUrl,
          FLAGGO_TETRIS_EXECUTABLE_DIGEST: executableDigest,
          FLAGGO_TETRIS_EVIDENCE_EXPECTATIONS: JSON.stringify(expectations),
        },
        maxBuffer: 10 * 1024 * 1024,
        signal,
        windowsHide: true,
      },
    );
  } catch (error) {
    const output = [error?.stdout, error?.stderr]
      .filter((value) => typeof value === "string" && value.trim() !== "")
      .join("\n");
    throw new Error(
      `Persisted Tetris evidence failed semantic validation.${
        output === "" ? "" : `\n${output}`
      }`,
      { cause: error },
    );
  }
}

async function assertRawOtlpInboxStorage({ initial, hosts, requests }) {
  assert.ok(requests.length >= 3);
  assert.deepEqual(
    new Set(requests.map((request) => request.path)),
    new Set(["/v1/logs", "/v1/metrics", "/v1/traces"]),
  );
  assert.ok(requests.every((request) =>
    request.contentEncoding === undefined
    && request.contentType === "application/json"
    && Number.isInteger(request.payloadLength)
    && request.payloadLength > 0
    && request.status === 200
  ));
  const expectedPayloadBytes = requests.reduce(
    (total, request) => total + request.payloadLength,
    0,
  );
  const stored = await readRawOtlpInboxHealth(hosts);
  assert.equal(
    stored.retainedBatchCount - initial.retainedBatchCount,
    requests.length,
  );
  assert.equal(
    stored.retainedPayloadBytes - initial.retainedPayloadBytes,
    expectedPayloadBytes,
  );
  assert.equal(stored.expiredBatchCount, 0);
  assert.equal(stored.expiredPayloadBytes, 0);
  assert.ok(stored.earliestReplayAt);
  assert.ok(stored.newestRetainedAt);
  assert.ok(stored.oldestRetainedAt);
  return stored;
}

async function readRawOtlpInboxHealth(hosts) {
  const response = await hosts.fetch(
    `${hosts.otelIngestionUrl}/health/ready`,
  );
  const body = await response.json();
  assert.equal(response.ok, true, JSON.stringify(body));
  assert.equal(body.status, "ready");
  for (const property of [
    "expiredBatchCount",
    "expiredPayloadBytes",
    "retainedBatchCount",
    "retainedPayloadBytes",
  ]) {
    assert.equal(
      Number.isSafeInteger(body.inbox[property]),
      true,
      `inbox '${property}' must be a safe integer`,
    );
  }
  return body.inbox;
}

async function postDecisionRest({
  authority,
  fetch,
  decisionUrl,
  contractName,
  contractDigest,
  attributes,
  signal,
}) {
  const url = `${decisionUrl}${resourceScopePath(authority)}/decision-contracts/${
    encodeURIComponent(contractName)
  }/versions/${encodeURIComponent(contractDigest)}/decisions`;
  const request = { attributes };
  assertNoRetiredRuntimeFields(request);
  const response = await fetch(url, {
    method: "POST",
    headers: {
      Accept: "application/json",
      "Content-Type": "application/json",
    },
    body: JSON.stringify(request),
    signal,
  });
  const body = await response.json();
  assert.equal(response.ok, true, JSON.stringify(body));
  assertNoRetiredRuntimeFields(body);
  return body;
}

async function readActiveExecutable({ hosts, contractName, contractDigest }) {
  const response = await hosts.fetch(`${hosts.contractUrl}${resourceScopePath(hosts.authority)}/decision-contracts/${
    encodeURIComponent(contractName)
  }/versions/${encodeURIComponent(contractDigest)}/executables`);
  const catalog = await response.json();
  assert.equal(response.ok, true, JSON.stringify(catalog));
  assert.equal(catalog.contractName, contractName);
  assert.equal(catalog.contractDigest, contractDigest);
  return catalog.activeExecutable;
}

async function decideWithSdk({ runtimeConfig, fetch, contractName, attributes }) {
  const { _random, ...applicationAttributes } = attributes;
  const client = createDecisionClient({ runtimeConfig, fetch, random: () => _random });
  const response = await client.decide(contractName, { attributes: applicationAttributes });
  assertNoRetiredRuntimeFields(response.value);
  return response.value;
}

function assertEquivalentDecision(actual, expected) {
  assert.equal(actual.result, expected.result);
  assert.deepEqual(actual.evaluation, expected.evaluation);
  assert.equal(actual.contractDigest, expected.contractDigest);
  assert.equal(actual.executableDigest, expected.executableDigest);
}

function assertNoRetiredRuntimeFields(value) {
  const retiredFields = new Set([
    "authoredExecutable",
    "confidence",
    "confirmation",
    "confirmationRequired",
    "confirmationToken",
    "contract",
    "evidence",
    "EvidenceSnapshot",
    "evidenceSnapshot",
    "exposure",
    "exposureId",
    "exposureToken",
    "fallback",
    "idempotencyKey",
    "runtimeTarget",
    "staticDefinition",
  ]);
  const pending = [value];
  while (pending.length > 0) {
    const current = pending.pop();
    if (current === null || typeof current !== "object") continue;
    if (Array.isArray(current)) {
      pending.push(...current);
      continue;
    }
    for (const [key, child] of Object.entries(current)) {
      assert.equal(
        retiredFields.has(key),
        false,
        `unexpected retired field '${key}'`,
      );
      pending.push(child);
    }
  }
}

async function startRecordingProxy(upstreamBaseUrl) {
  const requests = [];
  const server = createServer((request, response) => {
    void forward(request, response).catch((error) => {
      requests.push({
        path: request.url ?? "/",
        contentType: request.headers["content-type"],
        status: 502,
      });
      response.writeHead(502, { "Content-Type": "text/plain" });
      response.end(error instanceof Error ? error.message : String(error));
    });
  });
  await new Promise((resolve, reject) => {
    server.once("error", reject);
    server.listen(0, "127.0.0.1", () => {
      server.removeListener("error", reject);
      resolve();
    });
  });
  const address = server.address();
  if (address === null || typeof address === "string") {
    throw new Error("Telemetry proxy did not bind a TCP port.");
  }

  async function forward(request, response) {
    const chunks = [];
    for await (const chunk of request) chunks.push(chunk);
    const body = Buffer.concat(chunks);
    const path = request.url ?? "/";
    const contentType = request.headers["content-type"];
    const contentEncoding = request.headers["content-encoding"];
    const upstream = await fetch(new URL(path, upstreamBaseUrl), {
      method: request.method,
      headers: {
        ...(contentType === undefined ? {} : { "content-type": contentType }),
        ...(contentEncoding === undefined
          ? {}
          : { "content-encoding": contentEncoding }),
      },
      body,
    });
    const upstreamBody = Buffer.from(await upstream.arrayBuffer());
    requests.push({
      path,
      contentEncoding,
      contentType,
      payloadLength: body.length,
      status: upstream.status,
    });
    response.writeHead(upstream.status, {
      "Content-Type": upstream.headers.get("content-type")
        ?? "application/json",
    });
    response.end(upstreamBody);
  }

  let stopPromise;
  return {
    name: "tetris-otel-proxy",
    requests,
    url: `http://127.0.0.1:${address.port}`,
    get exited() {
      return !server.listening;
    },
    get unexpectedExit() {
      return undefined;
    },
    stop() {
      stopPromise ??= new Promise((resolve, reject) => {
        server.close((error) => error === undefined ? resolve() : reject(error));
      });
      return stopPromise;
    },
  };
}

async function main() {
  let preserveRunDirectory = false;
  const lifecycle = createHostLifecycle({
    removeRunDirectory: () => preserveRunDirectory
      ? Promise.resolve()
      : rm(runDirectory, { recursive: true, force: true }),
  });
  const uninstallSignalHandlers = installSignalHandlers(lifecycle);
  try {
    await runWithCleanup(
      async () => {
        try {
          return await runIntegration(lifecycle);
        } catch (error) {
          preserveRunDirectory = true;
          throw error;
        }
      },
      lifecycle,
      (cleanupError) => {
        process.stderr.write(`Cleanup failure: ${formatError(cleanupError)}\n`);
      },
    );
  } catch (error) {
    if (lifecycle.signalExitCode !== undefined) {
      process.exitCode = lifecycle.signalExitCode;
    } else {
      process.exitCode = 1;
      if (preserveRunDirectory) {
        process.stderr.write(
          `Integration artifacts preserved at ${runDirectory}\n`,
        );
      }
      process.stderr.write(`${formatError(error)}\n`);
    }
  } finally {
    uninstallSignalHandlers();
  }
}

function formatError(error) {
  return error instanceof Error
    ? error.stack ?? error.message
    : String(error);
}

await main();
