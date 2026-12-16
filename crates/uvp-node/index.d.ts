export interface UvpCoreDiagnostic {
  message: string;
}

export class UvpCoreValidationError extends Error {
  readonly code: "UVP_CORE_VALIDATION_ERROR";
  readonly infrastructure: false;
  readonly diagnostics: UvpCoreDiagnostic[];
  constructor(message: string, diagnostics: UvpCoreDiagnostic[]);
}

export class UvpCoreEngineError extends Error {
  readonly code:
    | "UVP_CORE_PANIC"
    | "UVP_CORE_INFRASTRUCTURE_ERROR"
    | "UVP_CORE_INVALID_ENVELOPE"
    | "UVP_CORE_ENGINE_ERROR";
  readonly infrastructure: true;
  readonly diagnostics?: UvpCoreDiagnostic[];
  constructor(
    message: string,
    options?: {
      code?: UvpCoreEngineError["code"];
      cause?: unknown;
      diagnostics?: UvpCoreDiagnostic[];
    }
  );
}

export function compile(request: unknown): unknown;
export function parseHook(request: unknown): unknown;
export function analyzeDock(request: unknown): unknown;
export function evaluateHook(request: unknown): unknown;
export function replay(request: unknown): unknown;
export function replayCompiledHook(request: unknown): unknown;
export function lintHook(request: unknown): unknown;
export function lintZhixu(request: unknown): unknown;
export function deriveDefinitionFingerprint(definition: unknown): string;
export function deriveDefinitionFingerprintJson(zhixuJson: string): string;
export function version(): string;
export function buildFingerprint(): string;
