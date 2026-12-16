#ifndef UVP_CORE_H
#define UVP_CORE_H

#ifdef __cplusplus
extern "C" {
#endif

char* uvp_compile_json(const char* request_json);
char* uvp_parse_hook_json(const char* request_json);
/* 静态 Dock 文档分析：请求为 {"target"?: "cloud" | "chain", "dock": <Dock 文档>,
 * "published": [{"uid": "<秩序实例 ID>", "definition": <Zhixu 文档>}...]}，其中
 * target 默认为 "cloud"，published[].uid 为宿主发布轨铸造的不透明秩序实例 ID
 * （非空、无首尾空白）；响应信封同其余 uvp_*_json，value 为 uvp.dock.v1 编译产物
 * （dkid/docHash/from/to/signalMap 含 resolved ids、rawExpression、validWhen AST、
 * dependencies 与 atoms）。 */
char* uvp_analyze_dock_json(const char* request_json);
char* uvp_eval_compiled_hook_json(const char* request_json);
char* uvp_replay_json(const char* request_json);
/* 云轨重放走带：请求为 {"ast": <统一 AST>, "gate"?: "hook|filter", "facts":
 * [{"signalName": "...", "arrivedAt": "<RFC3339>"}...按受理序], "now": "<RFC3339>"}，
 * value 为 {"status": "ready|wait|cxl|init", "dueAt"?: "<RFC3339>", "expiresAt"?: "<RFC3339>"}。 */
char* uvp_replay_compiled_hook_json(const char* request_json);
/* UVP Core Lint（PRD 109）：lint 不改变语言合法性——语义验证失败按
 * ok:false 信封返回，合法表达的 diagnostics 在 ok:true 的 value 里，
 * 是否阻塞由宿主侧 deny policy 决定。lint_hook 请求形态与
 * uvp_parse_hook_json 相同；lint_zhixu 请求为 {"profile"?: "evm_strict|cloud_compat", "definition": <Zhixu>}。 */
char* uvp_lint_hook_json(const char* request_json);
char* uvp_lint_zhixu_json(const char* request_json);

/* 定义逻辑指纹派生：请求为定义文档 JSON（object），响应信封与其余
 * uvp_*_json 相同；value 为 "0x<64hex>"（uvp:definition-fingerprint:v1 内容派生）。 */
char* uvp_derive_definition_fingerprint_json(const char* definition_json);
void uvp_free(char* ptr);
const char* uvp_core_version(void);
/* 构建指纹（git-<40hex>，对 Cargo.toml/Cargo.lock/crates/protocol 的 git ls-tree 取 SHA-256 前 40 位 hex）；
 * 宿主侧比对以识别陈旧产物。 */
const char* uvp_core_build_fingerprint(void);

#ifdef __cplusplus
}
#endif

#endif
