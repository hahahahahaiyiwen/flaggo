/*
 * Generated from Flaggo JSON Schemas. Do not edit by hand.
 * Run `npm run generate --workspace @flaggo/sdk` after schema changes.
 */

/**
 * This interface was referenced by `FlaggoManagementModelsV5`'s JSON-Schema
 * via the `definition` "Sha256Digest".
 */
export type Sha256Digest = string;
/**
 * This interface was referenced by `FlaggoManagementModelsV5`'s JSON-Schema
 * via the `definition` "DecisionName".
 */
export type DecisionName = string;
/**
 * This interface was referenced by `FlaggoManagementModelsV5`'s JSON-Schema
 * via the `definition` "AuthorityIdentifier".
 */
export type AuthorityIdentifier = string;
/**
 * A user-declared attribute name. Names beginning with '_' are reserved for Flaggo internal attributes.
 *
 * This interface was referenced by `FlaggoManagementModelsV5`'s JSON-Schema
 * via the `definition` "AttributeName".
 */
export type AttributeName = string;
/**
 * This interface was referenced by `FlaggoManagementModelsV5`'s JSON-Schema
 * via the `definition` "MemberName".
 */
export type MemberName = string;
/**
 * An expression in the DecisionContract's expression_syntax.
 *
 * This interface was referenced by `FlaggoManagementModelsV5`'s JSON-Schema
 * via the `definition` "Expression".
 */
export type Expression = string;
/**
 * This interface was referenced by `FlaggoManagementModelsV5`'s JSON-Schema
 * via the `definition` "JsonValue".
 */
export type JsonValue =
  | null
  | boolean
  | number
  | string
  | JsonValue[]
  | {
      [k: string]: JsonValue;
    };
/**
 * A JSON Schema 2020-12 document in the bounded flaggo.value-schema/v1 profile.
 *
 * This interface was referenced by `FlaggoManagementModelsV5`'s JSON-Schema
 * via the `definition` "ValueSchema".
 */
export type ValueSchema =
  | NullValueSchema
  | BooleanValueSchema
  | NumberValueSchema
  | IntegerValueSchema
  | StringValueSchema
  | ArrayValueSchema
  | ObjectValueSchema;
/**
 * This interface was referenced by `FlaggoManagementModelsV5`'s JSON-Schema
 * via the `definition` "AuthoredWhen".
 */
export type AuthoredWhen = NaturalLanguageWhen | ExpressionWhen;
/**
 * This interface was referenced by `FlaggoManagementModelsV5`'s JSON-Schema
 * via the `definition` "RuleReturn".
 */
export type RuleReturn = LiteralReturn | ExpressionReturn;
/**
 * This interface was referenced by `FlaggoManagementModelsV5`'s JSON-Schema
 * via the `definition` "WarningIssue".
 */
export type WarningIssue = ValidationIssue & {
  severity?: "warning";
};
/**
 * This interface was referenced by `FlaggoManagementModelsV5`'s JSON-Schema
 * via the `definition` "ErrorIssue".
 */
export type ErrorIssue = ValidationIssue & {
  severity?: "error";
};
/**
 * This interface was referenced by `FlaggoManagementModelsV5`'s JSON-Schema
 * via the `definition` "DecisionContractValidationResult".
 */
export type DecisionContractValidationResult = ValidDecisionContract | InvalidDecisionContract;

/**
 * Application intent, scoped decision versions and exact-target executable management.
 */
export interface FlaggoManagementModelsV5 {}
/**
 * Declared tenant, application, and environment scope bound into an immutable deployed DecisionContract.
 *
 * This interface was referenced by `FlaggoManagementModelsV5`'s JSON-Schema
 * via the `definition` "AuthorityScope".
 */
export interface AuthorityScope {
  tenant: AuthorityIdentifier;
  application: AuthorityIdentifier;
  environment: AuthorityIdentifier;
}
/**
 * This interface was referenced by `FlaggoManagementModelsV5`'s JSON-Schema
 * via the `definition` "NullValueSchema".
 */
export interface NullValueSchema {
  type: "null";
  description?: string;
}
/**
 * This interface was referenced by `FlaggoManagementModelsV5`'s JSON-Schema
 * via the `definition` "BooleanValueSchema".
 */
export interface BooleanValueSchema {
  type: "boolean";
  description?: string;
}
/**
 * This interface was referenced by `FlaggoManagementModelsV5`'s JSON-Schema
 * via the `definition` "NumberValueSchema".
 */
export interface NumberValueSchema {
  type: "number";
  minimum?: number;
  maximum?: number;
  exclusiveMinimum?: number;
  exclusiveMaximum?: number;
  multipleOf?: number;
  description?: string;
}
/**
 * This interface was referenced by `FlaggoManagementModelsV5`'s JSON-Schema
 * via the `definition` "IntegerValueSchema".
 */
export interface IntegerValueSchema {
  type: "integer";
  minimum?: number;
  maximum?: number;
  exclusiveMinimum?: number;
  exclusiveMaximum?: number;
  multipleOf?: number;
  description?: string;
}
/**
 * This interface was referenced by `FlaggoManagementModelsV5`'s JSON-Schema
 * via the `definition` "StringValueSchema".
 */
export interface StringValueSchema {
  type: "string";
  minLength?: number;
  maxLength?: number;
  description?: string;
}
/**
 * This interface was referenced by `FlaggoManagementModelsV5`'s JSON-Schema
 * via the `definition` "ArrayValueSchema".
 */
export interface ArrayValueSchema {
  type: "array";
  items: ValueSchema;
  minItems?: number;
  maxItems?: number;
  uniqueItems?: boolean;
  description?: string;
}
/**
 * This interface was referenced by `FlaggoManagementModelsV5`'s JSON-Schema
 * via the `definition` "ObjectValueSchema".
 */
export interface ObjectValueSchema {
  type: "object";
  properties: {
    [k: string]: ValueSchema;
  };
  /**
   * Required property names form an unordered set; order is non-semantic.
   *
   * @maxItems 256
   */
  required?: string[];
  additionalProperties: false;
  minProperties?: number;
  maxProperties?: number;
  description?: string;
}
/**
 * This interface was referenced by `FlaggoManagementModelsV5`'s JSON-Schema
 * via the `definition` "Attribute".
 */
export interface Attribute {
  name: AttributeName;
  schema: ValueSchema;
}
/**
 * This interface was referenced by `FlaggoManagementModelsV5`'s JSON-Schema
 * via the `definition` "Result".
 */
export interface Result {
  schema: ValueSchema;
  /**
   * Literal fallback result. Contract Acceptance verifies that it satisfies schema.
   */
  default:
    | null
    | boolean
    | number
    | string
    | JsonValue[]
    | {
        [k: string]: JsonValue;
      };
}
/**
 * This interface was referenced by `FlaggoManagementModelsV5`'s JSON-Schema
 * via the `definition` "NaturalLanguageWhen".
 */
export interface NaturalLanguageWhen {
  condition: string;
}
/**
 * This interface was referenced by `FlaggoManagementModelsV5`'s JSON-Schema
 * via the `definition` "ExpressionWhen".
 */
export interface ExpressionWhen {
  expression: Expression;
}
/**
 * This interface was referenced by `FlaggoManagementModelsV5`'s JSON-Schema
 * via the `definition` "LiteralReturn".
 */
export interface LiteralReturn {
  value: JsonValue;
}
/**
 * This interface was referenced by `FlaggoManagementModelsV5`'s JSON-Schema
 * via the `definition` "ExpressionReturn".
 */
export interface ExpressionReturn {
  expression: Expression;
}
/**
 * This interface was referenced by `FlaggoManagementModelsV5`'s JSON-Schema
 * via the `definition` "AuthoredRule".
 */
export interface AuthoredRule {
  name: MemberName;
  description?: string;
  when: AuthoredWhen;
  return: RuleReturn;
}
/**
 * This interface was referenced by `FlaggoManagementModelsV5`'s JSON-Schema
 * via the `definition` "AuthoredExecutable".
 */
export interface AuthoredExecutable {
  /**
   * Ordered first-match-wins rules. Rule names must be unique.
   *
   * @minItems 1
   */
  rules: AuthoredRule[];
}
/**
 * This interface was referenced by `FlaggoManagementModelsV5`'s JSON-Schema
 * via the `definition` "ApplicationObjective".
 */
export interface ApplicationObjective {
  /**
   * Original owner intent, or null if absent. Never the analyst's interpretation.
   */
  declaration: string | null;
}
/**
 * Immutable scoped definition. Sort attributes by name. Recursively visit attribute and result schemas through properties and items, removing descriptions and sorting each present required array by ascending UTF-16 code units. Omit authored rule descriptions and use canonical flaggo.cel/v1 text for when.expression and return.expression. Preserve rule order and literal arrays, including defaults. SHA-256 hash the RFC 8785 canonical JSON. Application intent, scheduling and telemetry are not part of the definition.
 *
 * This interface was referenced by `FlaggoManagementModelsV5`'s JSON-Schema
 * via the `definition` "DecisionContract".
 */
export interface DecisionContract {
  authority: AuthorityScope;
  name: DecisionName;
  expression_syntax: "flaggo.cel/v1";
  /**
   * User-declared runtime attributes. Attribute names must be unique; order is non-semantic.
   *
   * @maxItems 128
   */
  attributes: Attribute[];
  result: Result;
  authoredExecutable?: AuthoredExecutable;
}
/**
 * This interface was referenced by `FlaggoManagementModelsV5`'s JSON-Schema
 * via the `definition` "ExecutableRule".
 */
export interface ExecutableRule {
  name: MemberName;
  when: ExpressionWhen;
  return: RuleReturn;
}
/**
 * This interface was referenced by `FlaggoManagementModelsV5`'s JSON-Schema
 * via the `definition` "DecisionExecutable".
 */
export interface DecisionExecutable {
  contractDigest: Sha256Digest;
  kind: "rules";
  /**
   * Ordered deterministic rules. An empty array is the default executable.
   */
  rules: ExecutableRule[];
}
/**
 * This interface was referenced by `FlaggoManagementModelsV5`'s JSON-Schema
 * via the `definition` "AnalysisCandidateProvenance".
 */
export interface AnalysisCandidateProvenance {
  /**
   * Stable application workspace identity, independent of release, decision name and contract digest.
   */
  workspaceId: string;
  /**
   * Identifies one proposal in this workspace. Allocate distinct cycles for distinct targets, even in one application round. Preserve the original cycle and attempt on recovery.
   */
  cycleId: string;
  attemptId: string;
  /**
   * Digest of the sealed analysis manifest persisted in the workspace, including saved datasets and query times. No cycle-wide evidence snapshot boundary is implied.
   */
  analysisManifestDigest: string;
}
/**
 * This interface was referenced by `FlaggoManagementModelsV5`'s JSON-Schema
 * via the `definition` "AnalysisCandidateSubmission".
 */
export interface AnalysisCandidateSubmission {
  /**
   * Sealed target digest covering scope and name. Must equal the exact version in the route.
   */
  contractDigest: string;
  /**
   * Ordered deterministic rules proposed for the exact contract digest.
   *
   * @minItems 1
   */
  rules: ExecutableRule[];
  provenance: AnalysisCandidateProvenance;
}
/**
 * This interface was referenced by `FlaggoManagementModelsV5`'s JSON-Schema
 * via the `definition` "AnalysisCandidateResult".
 */
export interface AnalysisCandidateResult {
  contractName: DecisionName;
  contractDigest: Sha256Digest;
  executableDigest: Sha256Digest;
  /**
   * Current lifecycle state. A newly created admission is candidate; an exact retry may observe a worker-resolved active or inactive executable.
   */
  lifecycleState: "active" | "candidate" | "inactive";
  createdAt: string;
  /**
   * True for first admission of the workspace cycle; false for an exact retry.
   */
  created: boolean;
}
/**
 * This interface was referenced by `FlaggoManagementModelsV5`'s JSON-Schema
 * via the `definition` "ManagedDecisionExecutable".
 */
export interface ManagedDecisionExecutable {
  contractDigest: Sha256Digest;
  executableDigest: Sha256Digest;
  lifecycleState: "active" | "candidate" | "inactive";
  stateVersion: number;
  createdAt: string;
  activatedAt?: string;
  executable: DecisionExecutable;
  provenance?: JsonValue;
}
/**
 * This interface was referenced by `FlaggoManagementModelsV5`'s JSON-Schema
 * via the `definition` "DecisionExecutableCatalog".
 */
export interface DecisionExecutableCatalog {
  contractName: DecisionName;
  contractDigest: Sha256Digest;
  activeExecutable: ManagedDecisionExecutable;
  /**
   * Inactive Candidates ordered by createdAt descending and executableDigest descending.
   */
  candidates: ManagedDecisionExecutable[];
  /**
   * Opaque cursor for the next Candidate page, or null when this is the final page.
   */
  nextCursor: string | null;
}
/**
 * This interface was referenced by `FlaggoManagementModelsV5`'s JSON-Schema
 * via the `definition` "DecisionExecutableHistory".
 */
export interface DecisionExecutableHistory {
  contractName: DecisionName;
  contractDigest: Sha256Digest;
  /**
   * Retained active, candidate, and inactive executables ordered by createdAt descending and executableDigest descending.
   */
  executables: ManagedDecisionExecutable[];
  /**
   * Opaque cursor for the next history page, or null when this is the final page.
   */
  nextCursor: string | null;
}
/**
 * Optimistic-concurrency fence over both current runtime authority and the selected Candidate.
 *
 * This interface was referenced by `FlaggoManagementModelsV5`'s JSON-Schema
 * via the `definition` "DecisionExecutableActivationRequest".
 */
export interface DecisionExecutableActivationRequest {
  expectedActiveExecutableDigest: Sha256Digest;
  expectedActiveStateVersion: number;
  expectedCandidateStateVersion: number;
}
/**
 * This interface was referenced by `FlaggoManagementModelsV5`'s JSON-Schema
 * via the `definition` "DecisionExecutableActivationResult".
 */
export interface DecisionExecutableActivationResult {
  contractName: DecisionName;
  contractDigest: Sha256Digest;
  executable: ManagedDecisionExecutable;
  previousExecutableDigest: Sha256Digest;
  supersededCandidateCount: number;
}
/**
 * This interface was referenced by `FlaggoManagementModelsV5`'s JSON-Schema
 * via the `definition` "ValidationIssue".
 */
export interface ValidationIssue {
  code: string;
  severity: "error" | "warning";
  /**
   * JSON Pointer to the affected contract location; an empty string identifies the root.
   */
  path: string;
  message: string;
}
/**
 * This interface was referenced by `FlaggoManagementModelsV5`'s JSON-Schema
 * via the `definition` "ValidDecisionContract".
 */
export interface ValidDecisionContract {
  status: "valid";
  contractDigest: Sha256Digest;
  issues: WarningIssue[];
}
/**
 * This interface was referenced by `FlaggoManagementModelsV5`'s JSON-Schema
 * via the `definition` "InvalidDecisionContract".
 */
export interface InvalidDecisionContract {
  status: "invalid";
  /**
   * @minItems 1
   */
  issues: ValidationIssue[];
}
/**
 * This interface was referenced by `FlaggoManagementModelsV5`'s JSON-Schema
 * via the `definition` "DecisionContractVersionSummary".
 */
export interface DecisionContractVersionSummary {
  contractDigest: Sha256Digest;
  /**
   * The accepted version has an active executable. Its serving identity can change independently of the contract digest.
   */
  status: "ready";
  acceptedAt: string;
  activeExecutableDigest: Sha256Digest;
}
/**
 * This interface was referenced by `FlaggoManagementModelsV5`'s JSON-Schema
 * via the `definition` "DecisionContractVersion".
 */
export interface DecisionContractVersion {
  name: DecisionName;
  contractDigest: Sha256Digest;
  /**
   * The accepted version has an active executable. Its serving identity can change independently of the contract digest.
   */
  status: "ready";
  acceptedAt: string;
  activeExecutableDigest: Sha256Digest;
  contract: DecisionContract1;
}
/**
 * The immutable accepted contract document. Its name must equal the enclosing resource name.
 */
export interface DecisionContract1 {
  authority: AuthorityScope;
  name: DecisionName;
  expression_syntax: "flaggo.cel/v1";
  /**
   * User-declared runtime attributes. Attribute names must be unique; order is non-semantic.
   *
   * @maxItems 128
   */
  attributes: Attribute[];
  result: Result;
  authoredExecutable?: AuthoredExecutable;
}
/**
 * This interface was referenced by `FlaggoManagementModelsV5`'s JSON-Schema
 * via the `definition` "ContractVersionCatalogEntry".
 */
export interface ContractVersionCatalogEntry {
  name: DecisionName;
  contractDigest: Sha256Digest;
  activeExecutableDigest: Sha256Digest;
}
/**
 * This interface was referenced by `FlaggoManagementModelsV5`'s JSON-Schema
 * via the `definition` "ContractVersionCatalog".
 */
export interface ContractVersionCatalog {
  /**
   * One entry per visible accepted digest in this application, sorted by name then contractDigest ascending (ordinal).
   *
   * @maxItems 200
   */
  versions: ContractVersionCatalogEntry[];
  /**
   * Opaque continuation in the same scope, or null on the final page.
   */
  nextCursor: string | null;
}
/**
 * This interface was referenced by `FlaggoManagementModelsV5`'s JSON-Schema
 * via the `definition` "DecisionContractVersionList".
 */
export interface DecisionContractVersionList {
  name: DecisionName;
  currentContractDigest: Sha256Digest;
  /**
   * Versions ordered by acceptedAt descending and then contractDigest descending.
   */
  versions: DecisionContractVersionSummary[];
  /**
   * Opaque cursor for the next page, or null when this is the final page.
   */
  nextCursor: string | null;
}
/**
 * Validate the authority-free file here. Inject the manifest authority once, then validate and digest the scoped DecisionContract.
 *
 * This interface was referenced by `FlaggoManagementModelsV5`'s JSON-Schema
 * via the `definition` "DecisionContractDefinition".
 */
export interface DecisionContractDefinition {
  name: DecisionName;
  expression_syntax: "flaggo.cel/v1";
  /**
   * User-declared runtime attributes. Attribute names must be unique; order is non-semantic.
   *
   * @maxItems 128
   */
  attributes: Attribute[];
  result: Result;
  authoredExecutable?: AuthoredExecutable;
}
