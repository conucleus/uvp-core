//! 浏览器 WASM 绑定：薄封装 `uvp-hook-dsl::rpn` 逐节点四态求值器，
//! 所有 u64 时间戳与延时在 JSON 边界均使用十进制字符串编码以保持全精度。

use wasm_bindgen::prelude::*;

pub fn evaluate_rpn_rule_wire(input_json: &str) -> Result<String, String> {
    uvp_hook_dsl::evaluate_rpn_rule_wire_json(input_json)
}

#[wasm_bindgen]
pub fn evaluate_rpn_rule_json(input_json: &str) -> Result<String, JsValue> {
    evaluate_rpn_rule_wire(input_json).map_err(|err_json| JsValue::from_str(&err_json))
}

pub fn evaluate_hook_wire(input_json: &str) -> Result<String, String> {
    uvp_hook_dsl::evaluate_hook_wire_json(input_json)
}

#[wasm_bindgen]
pub fn evaluate_hook_json(input_json: &str) -> Result<String, JsValue> {
    evaluate_hook_wire(input_json).map_err(|err_json| JsValue::from_str(&err_json))
}

pub fn evaluate_dock_window_wire(input_json: &str) -> Result<String, String> {
    uvp_hook_dsl::evaluate_dock_window_wire_json(input_json)
}

#[wasm_bindgen]
pub fn evaluate_dock_window_json(input_json: &str) -> Result<String, JsValue> {
    evaluate_dock_window_wire(input_json).map_err(|err_json| JsValue::from_str(&err_json))
}

#[wasm_bindgen]
pub fn core_version() -> String {
    uvp_hook_dsl::CORE_VERSION.to_string()
}

#[wasm_bindgen]
pub fn build_fingerprint() -> String {
    env!("UVP_BUILD_FINGERPRINT").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_boundary_returns_evaluated_result_and_structured_errors() {
        let ok = evaluate_rpn_rule_wire(
            r#"{"instructions":[{"op":"SIGNAL","sourceId":"buyer","signalId":"main.cmp"}],"signals":[{"sourceId":"buyer","signalId":"main.cmp","submittedAt":"100"}],"now":"100"}"#,
        )
        .expect("valid request succeeds");
        assert!(ok.contains("\"state\":\"ready\""));
        assert!(ok.contains("\"readyAt\":\"100\""));

        let err = evaluate_rpn_rule_wire(r#"{"instructions":[],"signals":[],"now":"100"}"#)
            .expect_err("empty instructions must return structured error");
        assert!(err.contains("\"code\":\"EMPTY_INSTRUCTIONS\""));
        assert_eq!(core_version(), uvp_hook_dsl::CORE_VERSION);
        let fp = build_fingerprint();
        assert!(
            fp.starts_with("git-") || fp.starts_with("no-git-"),
            "unexpected build fingerprint: {fp}"
        );
    }
}
