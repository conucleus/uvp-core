const { existsSync } = require("node:fs");
const { join } = require("node:path");

const here = __dirname;
const candidates = [
  join(here, "uvp_node.node"),
  join(here, "uvp-core-node.node"),
  join(here, "../../target/release/libuvp_node.dylib"),
  join(here, "../../target/release/libuvp_node.so"),
  join(here, "../../target/release/uvp_node.dll"),
  join(here, "../../target/debug/libuvp_node.dylib"),
  join(here, "../../target/debug/libuvp_node.so"),
  join(here, "../../target/debug/uvp_node.dll")
];

let native;
for (const candidate of candidates) {
  if (!existsSync(candidate)) {
    continue;
  }
  const mod = { exports: {} };
  process.dlopen(mod, candidate);
  native = mod.exports;
  break;
}

if (!native) {
  throw new Error("uvp-core native module is not built; run `pnpm --filter @conucleus/uvp-core-node build`");
}

class UvpCoreValidationError extends Error {
  constructor(message, diagnostics) {
    super(message);
    this.name = "UvpCoreValidationError";
    this.code = "UVP_CORE_VALIDATION_ERROR";
    this.infrastructure = false;
    this.diagnostics = diagnostics;
  }
}

class UvpCoreEngineError extends Error {
  constructor(message, options = {}) {
    super(message, options.cause ? { cause: options.cause } : undefined);
    this.name = "UvpCoreEngineError";
    this.code = options.code || "UVP_CORE_ENGINE_ERROR";
    this.infrastructure = true;
    this.diagnostics = options.diagnostics;
  }
}

function invokeNative(fn, request) {
  let raw;
  try {
    raw = fn(JSON.stringify(request));
  } catch (err) {
    const message = err instanceof Error ? err.message : String(err);
    const code = /panicked:/i.test(message) ? "UVP_CORE_PANIC" : "UVP_CORE_ENGINE_ERROR";
    throw new UvpCoreEngineError(message, { code, cause: err });
  }
  return unwrap(raw);
}

function unwrap(raw) {
  let envelope;
  try {
    envelope = JSON.parse(raw);
  } catch (err) {
    throw new UvpCoreEngineError(
      `uvp-core returned invalid JSON envelope: ${err instanceof Error ? err.message : String(err)}`,
      { code: "UVP_CORE_INVALID_ENVELOPE", cause: err }
    );
  }
  if (!envelope.ok) {
    const diagnostics = Array.isArray(envelope.diagnostics) ? envelope.diagnostics : [];
    const message = diagnostics.map((item) => item.message).join("; ") || "uvp-core error";
    if (envelope.infrastructure) {
      throw new UvpCoreEngineError(message, {
        code: "UVP_CORE_INFRASTRUCTURE_ERROR",
        diagnostics
      });
    }
    throw new UvpCoreValidationError(message, diagnostics);
  }
  return envelope.value;
}

exports.UvpCoreValidationError = UvpCoreValidationError;
exports.UvpCoreEngineError = UvpCoreEngineError;

exports.compile = function compile(request) {
  return invokeNative(native.compileJson, request);
};

exports.parseHook = function parseHook(request) {
  return invokeNative(native.parseHookJson, request);
};

exports.analyzeDock = function analyzeDock(request) {
  return invokeNative(native.analyzeDockJson, request);
};

exports.evaluateHook = function evaluateHook(request) {
  return invokeNative(native.evalCompiledHookJson, request);
};

exports.replay = function replay(request) {
  return invokeNative(native.replayJson, request);
};

exports.replayCompiledHook = function replayCompiledHook(request) {
  return invokeNative(native.replayCompiledHookJson, request);
};

exports.lintHook = function lintHook(request) {
  return invokeNative(native.lintHookJson, request);
};

exports.lintZhixu = function lintZhixu(request) {
  return invokeNative(native.lintZhixuJson, request);
};

exports.deriveDefinitionFingerprint = function deriveDefinitionFingerprint(definition) {
  return invokeNative(native.deriveDefinitionFingerprintJson, definition);
};

exports.deriveDefinitionFingerprintJson = function deriveDefinitionFingerprintJson(zhixuJson) {
  if (typeof zhixuJson !== "string") {
    throw new UvpCoreValidationError("definition JSON must be a string", [
      { message: "definition JSON must be a string" }
    ]);
  }
  try {
    return native.deriveDefinitionFingerprintJson(zhixuJson);
  } catch (err) {
    const message = err instanceof Error ? err.message : String(err);
    const code = /panicked:/i.test(message) ? "UVP_CORE_PANIC" : "UVP_CORE_ENGINE_ERROR";
    throw new UvpCoreEngineError(message, { code, cause: err });
  }
};

exports.version = function version() {
  return native.version();
};

exports.buildFingerprint = function buildFingerprint() {
  return native.buildFingerprint();
};
