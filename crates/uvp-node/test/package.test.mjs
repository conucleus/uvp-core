import assert from "node:assert/strict";
import { createRequire } from "node:module";
import test from "node:test";
import {
  deriveDefinitionFingerprint,
  deriveDefinitionFingerprintJson,
  lintHook,
  parseHook
} from "../index.js";

const request = {
  profile: "cloud_compat",
  hookName: "HOOK",
  hook: "main.cmp"
};

test("loads the ESM and CommonJS package entry points", () => {
  const require = createRequire(import.meta.url);
  const commonjs = require("../index.cjs");

  const esmResult = parseHook(request);
  const commonjsResult = commonjs.parseHook(request);

  assert.equal(esmResult.normalizedExpression, request.hook);
  assert.deepEqual(commonjsResult, esmResult);
});

test("lintHook reports diagnostics without rejecting the legal hook", () => {
  const require = createRequire(import.meta.url);
  const commonjs = require("../index.cjs");

  const esmResult = lintHook({
    profile: "evm_strict",
    hookName: "DUP",
    hook: "main.cmp & main.cmp"
  });
  const commonjsResult = commonjs.lintHook({
    profile: "evm_strict",
    hookName: "DUP",
    hook: "main.cmp & main.cmp"
  });

  assert.deepEqual(commonjsResult, esmResult);
  assert.equal(esmResult.diagnostics.length, 1);
  assert.equal(esmResult.diagnostics[0].code, "UVP-L001");
  assert.equal(esmResult.diagnostics[0].severity, "warning");
});

test("deriveDefinitionFingerprintJson matches unwrapped deriveDefinitionFingerprint across ESM and CJS", () => {
  const require = createRequire(import.meta.url);
  const commonjs = require("../index.cjs");

  const definition = {
    apiVersion: "uvp/v0",
    kind: "Zhixu",
    metadata: { name: "demo" },
    spec: {
      stages: [
        {
          name: "main",
          executor: { supplierType: "organization", supplierID: "org-1" },
          sendSignals: [{ name: "cmp", trigger: true }]
        }
      ]
    }
  };

  const rawEsm = deriveDefinitionFingerprintJson(JSON.stringify(definition));
  const rawCjs = commonjs.deriveDefinitionFingerprintJson(JSON.stringify(definition));
  assert.equal(rawCjs, rawEsm);

  const envelope = JSON.parse(rawEsm);
  assert.equal(envelope.ok, true);
  assert.match(envelope.value, /^0x[0-9a-f]{64}$/);
  assert.equal(deriveDefinitionFingerprint(definition), envelope.value);
  assert.equal(commonjs.deriveDefinitionFingerprint(definition), envelope.value);
});
