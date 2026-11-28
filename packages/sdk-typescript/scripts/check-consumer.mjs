import { execFileSync } from "node:child_process";
import { copyFile, mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";

const root = resolve(import.meta.dirname, "../../..");
const sdk = resolve(root, "packages/sdk-typescript");
const dir = await mkdtemp(join(tmpdir(), "flaggo-sdk-consumer-"));
const npm = (...args) => execFileSync(process.execPath, [process.env.npm_execpath, ...args], {
  cwd: dir, stdio: "inherit",
});
try {
  const { version, devDependencies } = JSON.parse(await readFile(join(sdk, "package.json")));
  const repo = JSON.parse(await readFile(join(root, "package.json")));
  await writeFile(join(dir, "package.json"), JSON.stringify({
    private: true, type: "module",
    devDependencies: {
      typescript: repo.devDependencies.typescript, "@types/node": devDependencies["@types/node"],
    },
  }));
  npm("pack", sdk, "--ignore-scripts", "--quiet");
  npm("install", `./flaggo-sdk-${version}.tgz`, "--ignore-scripts", "--no-audit", "--no-fund");
  const fixtures = {
    configuration: "deployment/01-generate-runtime-configuration",
    deployment: "management/decision-contract/03-put-ready",
    decision: "runtime/decisions/01-rule-result",
    rateLimit: "errors/rate-01-rate-limited",
    receipt: "telemetry/01-decision-received",
  };
  for (const [name, path] of Object.entries(fixtures)) {
    const body = await readFile(resolve(root, `contracts/fixtures/${path}.json`), "utf8");
    await writeFile(join(dir, `${name}.ts`), `export default ${body.trim()} as const;\n`);
  }
  await copyFile(join(sdk, "scripts", "consumer.mts"), join(dir, "consumer.mts"));
  execFileSync(process.execPath, [join(dir, "node_modules/typescript/bin/tsc"),
    "--strict", "--target", "ES2022", "--module", "NodeNext", "consumer.mts"], { cwd: dir, stdio: "inherit" });
  execFileSync(process.execPath, ["consumer.mjs"], { cwd: dir, stdio: "inherit" });
} finally {
  await rm(dir, { recursive: true, force: true });
}
