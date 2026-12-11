//! UVP Core Lint v1。

use crate::{ast::normalize_tight, Expr, HookError, Profile, SEMANTIC_VERSION};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use thiserror::Error;

pub const MAX_LINT_BOOLEAN_DEPTH: usize = 8;
pub const MAX_LINT_BOOLEAN_OPERANDS: usize = 16;
pub const MAX_LINT_NODES: usize = 4096;
pub const MAX_PAIRWISE_HOOKS: usize = 64;
const IMPLICATION_BUDGET: usize = 10_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Span {
    pub start_byte: usize,
    pub end_byte: usize,
}

impl Span {
    pub fn new(start_byte: usize, end_byte: usize) -> Self {
        Self {
            start_byte,
            end_byte,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Error,
    Warning,
    Info,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Category {
    Correctness,
    Redundancy,
    Temporal,
    Relation,
    Maintainability,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RelatedSpan {
    pub span: Span,
    pub label: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LintProof {
    pub kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rule: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub premise: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conclusion: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LintDiagnostic {
    pub code: &'static str,
    pub severity: Severity,
    pub category: Category,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hook_name: Option<String>,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub explanation: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub primary_span: Option<Span>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub related_spans: Vec<RelatedSpan>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proof: Option<LintProof>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LintReport {
    pub semantic_version: String,
    pub diagnostics: Vec<LintDiagnostic>,
}

#[derive(Debug, Error)]
pub enum LintError {
    #[error("{0}")]
    Message(String),
}

impl From<HookError> for LintError {
    fn from(err: HookError) -> Self {
        LintError::Message(err.to_string())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProofResult {
    Proven(ProofReason),
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProofReason {
    Reflexive,
    AndMember,
    OrMember,
    DelayReady,
    DelayDominance,
    OrBranches,
}

impl ProofReason {
    pub fn as_rule(self) -> &'static str {
        match self {
            ProofReason::Reflexive => "reflexive",
            ProofReason::AndMember => "and_member",
            ProofReason::OrMember => "or_member",
            ProofReason::DelayReady => "delay_ready",
            ProofReason::DelayDominance => "delay_dominance",
            ProofReason::OrBranches => "or_branches",
        }
    }
}

pub fn semantic_fingerprint(expr: &Expr) -> String {
    normalize_tight(expr)
}

pub fn same_expr(a: &Expr, b: &Expr) -> bool {
    match (a, b) {
        (Expr::Signal(la), Expr::Signal(lb)) => la == lb,
        (Expr::Not(la), Expr::Not(lb)) => same_expr(la, lb),
        (Expr::And(la), Expr::And(lb)) | (Expr::Or(la), Expr::Or(lb)) => {
            la.len() == lb.len() && la.iter().zip(lb.iter()).all(|(x, y)| same_expr(x, y))
        }
        (
            Expr::Delay {
                expr: la,
                duration_seconds: da,
                ..
            },
            Expr::Delay {
                expr: lb,
                duration_seconds: db,
                ..
            },
        ) => da == db && same_expr(la, lb),
        _ => false,
    }
}

pub fn ready_implies(a: &Expr, b: &Expr) -> ProofResult {
    let mut budget = IMPLICATION_BUDGET;
    implies(a, b, &mut budget)
}

fn implies(a: &Expr, b: &Expr, budget: &mut usize) -> ProofResult {
    if *budget == 0 {
        return ProofResult::Unknown;
    }
    *budget -= 1;
    if same_expr(a, b) {
        return ProofResult::Proven(ProofReason::Reflexive);
    }
    match a {
        Expr::And(terms) => {
            for term in terms {
                if let ProofResult::Proven(reason) = implies(term, b, budget) {
                    return ProofResult::Proven(reason);
                }
            }
        }
        Expr::Or(terms) => {
            let mut all = !terms.is_empty();
            for term in terms {
                if implies(term, b, budget) == ProofResult::Unknown {
                    all = false;
                    break;
                }
            }
            if all {
                return ProofResult::Proven(ProofReason::OrBranches);
            }
        }
        Expr::Delay {
            expr: inner,
            duration_seconds,
            ..
        } => {
            if let Expr::Delay {
                expr: b_inner,
                duration_seconds: b_duration,
                ..
            } = b
            {
                if same_expr(inner, b_inner) && duration_seconds >= b_duration {
                    return ProofResult::Proven(ProofReason::DelayDominance);
                }
            }
            if let ProofResult::Proven(_) = implies(inner, b, budget) {
                return ProofResult::Proven(ProofReason::DelayReady);
            }
        }
        Expr::Signal(_) | Expr::Not(_) => {}
    }
    match b {
        Expr::Or(b_terms) => {
            for term in b_terms {
                if let ProofResult::Proven(reason) = implies(a, term, budget) {
                    return ProofResult::Proven(reason);
                }
            }
        }
        Expr::And(b_terms) => {
            let mut all = !b_terms.is_empty();
            for term in b_terms {
                if implies(a, term, budget) == ProofResult::Unknown {
                    all = false;
                    break;
                }
            }
            if all {
                return ProofResult::Proven(ProofReason::AndMember);
            }
        }
        Expr::Signal(_) | Expr::Not(_) | Expr::Delay { .. } => {}
    }
    ProofResult::Unknown
}

fn intersect_branch_sets(
    terms: &[Expr],
    collect: fn(&Expr, &mut BTreeSet<String>),
    out: &mut BTreeSet<String>,
) {
    let mut intersection: Option<BTreeSet<String>> = None;
    for term in terms {
        let mut term_set = BTreeSet::new();
        collect(term, &mut term_set);
        intersection = Some(match intersection {
            None => term_set,
            Some(current) => current.intersection(&term_set).cloned().collect(),
        });
    }
    for key in intersection.into_iter().flatten() {
        out.insert(key);
    }
}

fn forced_positive(expr: &Expr, out: &mut BTreeSet<String>) {
    match expr {
        Expr::Signal(signal) => {
            out.insert(signal.clone());
        }
        Expr::Not(_) => {}
        Expr::Delay { expr: inner, .. } => forced_positive(inner, out),
        Expr::And(terms) => {
            for term in terms {
                forced_positive(term, out);
            }
        }
        Expr::Or(terms) => intersect_branch_sets(terms, forced_positive, out),
    }
}

fn forced_negative(expr: &Expr, out: &mut BTreeSet<String>) {
    match expr {
        Expr::Not(inner) => {
            if let Expr::Signal(signal) = inner.as_ref() {
                out.insert(signal.clone());
            }
        }
        Expr::Signal(_) => {}
        Expr::Delay { expr: inner, .. } => forced_negative(inner, out),
        Expr::And(terms) => {
            for term in terms {
                forced_negative(term, out);
            }
        }
        Expr::Or(terms) => intersect_branch_sets(terms, forced_negative, out),
    }
}

pub fn contradicts(a: &Expr, b: &Expr) -> Option<String> {
    let mut a_pos = BTreeSet::new();
    forced_positive(a, &mut a_pos);
    let mut b_neg = BTreeSet::new();
    forced_negative(b, &mut b_neg);
    if let Some(signal) = a_pos.intersection(&b_neg).next() {
        return Some(signal.clone());
    }
    let mut a_neg = BTreeSet::new();
    forced_negative(a, &mut a_neg);
    let mut b_pos = BTreeSet::new();
    forced_positive(b, &mut b_pos);
    a_neg.intersection(&b_pos).next().cloned()
}

fn provably_impossible(expr: &Expr) -> bool {
    match expr {
        Expr::Signal(_) | Expr::Not(_) => false,
        Expr::Delay { expr: inner, .. } => provably_impossible(inner),
        Expr::And(terms) => {
            terms.iter().any(provably_impossible)
                || (terms.len() <= MAX_PAIRWISE_GROUP_OPERANDS
                    && terms.iter().enumerate().any(|(i, left)| {
                        terms[i + 1..]
                            .iter()
                            .any(|right| contradicts(left, right).is_some())
                    }))
        }
        Expr::Or(terms) => terms.iter().all(provably_impossible),
    }
}

fn boolean_depth(expr: &Expr) -> usize {
    match expr {
        Expr::Signal(_) => 0,
        Expr::Not(inner) => boolean_depth(inner),
        Expr::Delay { expr: inner, .. } => boolean_depth(inner),
        Expr::And(terms) | Expr::Or(terms) => {
            1 + terms.iter().map(boolean_depth).max().unwrap_or_default()
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpannedExpr {
    pub expr: Expr,
    pub span: Span,
    pub children: Vec<SpannedExpr>,
}

impl SpannedExpr {
    pub fn build(expr: &Expr, spans: &[Span]) -> SpannedExpr {
        let mut iter = spans.iter().copied();
        match Self::try_build(expr, &mut iter) {
            Some(tree) if iter.next().is_none() => tree,
            _ => Self::spanless(expr),
        }
    }

    fn try_build(
        expr: &Expr,
        spans: &mut std::iter::Copied<std::slice::Iter<'_, Span>>,
    ) -> Option<SpannedExpr> {
        let children = match expr {
            Expr::Signal(_) => Vec::new(),
            Expr::Not(inner) => vec![Self::try_build(inner, spans)?],
            Expr::And(terms) | Expr::Or(terms) => terms
                .iter()
                .map(|term| Self::try_build(term, spans))
                .collect::<Option<Vec<_>>>()?,
            Expr::Delay { expr: inner, .. } => vec![Self::try_build(inner, spans)?],
        };
        let span = spans.next()?;
        Some(SpannedExpr {
            expr: expr.clone(),
            span,
            children,
        })
    }

    fn spanless(expr: &Expr) -> SpannedExpr {
        let children = match expr {
            Expr::Signal(_) => Vec::new(),
            Expr::Not(inner) => vec![Self::spanless(inner)],
            Expr::And(terms) | Expr::Or(terms) => terms.iter().map(Self::spanless).collect(),
            Expr::Delay { expr: inner, .. } => vec![Self::spanless(inner)],
        };
        SpannedExpr {
            expr: expr.clone(),
            span: Span::new(0, 0),
            children,
        }
    }

    fn node_count(&self) -> usize {
        1 + self
            .children
            .iter()
            .map(SpannedExpr::node_count)
            .sum::<usize>()
    }
}

pub struct HookLintResult {
    pub report: LintReport,
    pub condition: Expr,
    pub source: String,
    pub normalized_expression: String,
}

pub fn lint_hook_with_condition(
    _profile: Profile,
    gate: crate::Gate,
    hook_name: &str,
    hook: &str,
) -> Result<HookLintResult, LintError> {
    crate::parser::validate_hook_name(hook_name)?;
    let (hook_expr, spans) = crate::parser::parse_hook_expr_with_spans(hook)?;
    match gate {
        crate::Gate::Hook => crate::ast::validate_hook(&hook_expr.condition)?,
        crate::Gate::Filter => crate::ast::validate_filter_hook(&hook_expr.condition)?,
    }
    let normalized_expression = format!(
        "{}::{}",
        hook_expr.source,
        normalize_tight(&hook_expr.condition)
    );
    let tree = SpannedExpr::build(&hook_expr.condition, &spans);
    let diagnostics = lint_spanned_tree(&tree, hook_name);
    Ok(HookLintResult {
        report: LintReport {
            semantic_version: SEMANTIC_VERSION.to_string(),
            diagnostics,
        },
        condition: hook_expr.condition,
        source: hook_expr.source,
        normalized_expression,
    })
}

pub fn lint_hook(
    profile: Profile,
    gate: crate::Gate,
    hook_name: &str,
    hook: &str,
) -> Result<LintReport, LintError> {
    lint_hook_with_condition(profile, gate, hook_name, hook).map(|result| result.report)
}

pub fn header_source_diagnostic(
    hook_source: &str,
    receiving_source: &str,
    hook_name: &str,
) -> Option<LintDiagnostic> {
    if hook_source.is_empty() || receiving_source.is_empty() || hook_source == receiving_source {
        return None;
    }
    Some(LintDiagnostic {
        code: "UVP-L023",
        severity: Severity::Warning,
        category: Category::Maintainability,
        hook_name: Some(hook_name.to_string()),
        message: format!(
            "hook header source `{hook_source}` differs from the receiving stage source \
             `{receiving_source}`"
        ),
        explanation: Some(format!(
            "legal, but this waits for a cross-source signal landing under `{hook_source}` \
             on this order; it is not \"notify me on every occurrence elsewhere\" — the hook \
             only fires when the `{hook_source}` fact arrives on this very order"
        )),
        primary_span: None,
        related_spans: Vec::new(),
        proof: None,
    })
}

pub fn lint_hook_in_stage(
    profile: Profile,
    gate: crate::Gate,
    hook_name: &str,
    hook: &str,
    receiving_source: &str,
) -> Result<HookLintResult, LintError> {
    let mut result = lint_hook_with_condition(profile, gate, hook_name, hook)?;
    if let Some(diagnostic) = header_source_diagnostic(&result.source, receiving_source, hook_name)
    {
        result.report.diagnostics.push(diagnostic);
    }
    Ok(result)
}

pub fn lint_spanned_tree(tree: &SpannedExpr, hook_name: &str) -> Vec<LintDiagnostic> {
    let expensive = tree.node_count() <= MAX_LINT_NODES;
    let mut diagnostics = Vec::new();
    if boolean_depth(&tree.expr) > MAX_LINT_BOOLEAN_DEPTH {
        diagnostics.push(lint_excessive_boolean_depth(tree, hook_name));
    }
    collect_group_diagnostics(tree, hook_name, expensive, &mut diagnostics);
    diagnostics.sort_by(|left, right| {
        left.code
            .cmp(right.code)
            .then(
                left.primary_span
                    .unwrap_or(Span::new(0, 0))
                    .start_byte
                    .cmp(&right.primary_span.unwrap_or(Span::new(0, 0)).start_byte),
            )
            .then(left.message.cmp(&right.message))
    });
    diagnostics.dedup_by(|left, right| left == right);
    diagnostics
}

const MAX_PAIRWISE_GROUP_OPERANDS: usize = 64;

fn collect_group_diagnostics(
    node: &SpannedExpr,
    hook_name: &str,
    expensive: bool,
    out: &mut Vec<LintDiagnostic>,
) {
    if matches!(node.expr, Expr::And(_) | Expr::Or(_)) {
        if node.children.len() > MAX_LINT_BOOLEAN_OPERANDS {
            out.push(lint_excessive_operand_count(node, hook_name));
        }
        if expensive {
            lint_duplicate_terms(node, hook_name, out);
            if node.children.len() <= MAX_PAIRWISE_GROUP_OPERANDS {
                lint_absorbed_terms(node, hook_name, out);
                lint_dominated_delays(node, hook_name, out);
                if matches!(node.expr, Expr::And(_)) {
                    lint_impossible_conjunction(node, hook_name, out);
                } else {
                    lint_dead_or_branches(node, hook_name, out);
                }
            }
        }
    }
    for child in &node.children {
        collect_group_diagnostics(child, hook_name, expensive, out);
    }
}

fn group_kind(node: &SpannedExpr) -> &'static str {
    match node.expr {
        Expr::And(_) => "AND",
        Expr::Or(_) => "OR",
        _ => "boolean",
    }
}

fn expr_str(expr: &Expr) -> String {
    normalize_tight(expr)
}

fn semantic_key(expr: &Expr) -> String {
    match expr {
        Expr::Signal(signal) => signal.clone(),
        Expr::Not(inner) => format!("~({})", semantic_key(inner)),
        Expr::Delay {
            expr,
            duration_seconds,
            ..
        } => format!("({})+{}s", semantic_key(expr), duration_seconds),
        Expr::And(terms) => format!(
            "({})",
            terms.iter().map(semantic_key).collect::<Vec<_>>().join("&")
        ),
        Expr::Or(terms) => format!(
            "({})",
            terms.iter().map(semantic_key).collect::<Vec<_>>().join("|")
        ),
    }
}

fn lint_duplicate_terms(group: &SpannedExpr, hook_name: &str, out: &mut Vec<LintDiagnostic>) {
    let mut seen: BTreeMap<String, Vec<&SpannedExpr>> = BTreeMap::new();
    for child in &group.children {
        seen.entry(semantic_key(&child.expr))
            .or_default()
            .push(child);
    }
    for (_, occurrences) in seen {
        if occurrences.len() < 2 {
            continue;
        }
        let first = occurrences[0];
        let fingerprint = expr_str(&first.expr);
        out.push(LintDiagnostic {
            code: "UVP-L001",
            severity: Severity::Warning,
            category: Category::Redundancy,
            hook_name: Some(hook_name.to_string()),
            message: format!(
                "duplicate operand in {} group: `{fingerprint}` appears {} times",
                group_kind(group),
                occurrences.len()
            ),
            explanation: Some(format!(
                "operand `{fingerprint}` is structurally identical; the extra occurrences can never change the group's readiness"
            )),
            primary_span: Some(first.span),
            related_spans: occurrences[1..]
                .iter()
                .map(|occurrence| RelatedSpan {
                    span: occurrence.span,
                    label: "duplicate".to_string(),
                })
                .collect(),
            proof: Some(LintProof {
                kind: "duplicate_term",
                rule: Some("identical_subtree"),
                premise: Some(fingerprint.clone()),
                conclusion: Some(fingerprint),
            }),
        });
    }
}

fn lint_impossible_conjunction(
    group: &SpannedExpr,
    hook_name: &str,
    out: &mut Vec<LintDiagnostic>,
) {
    for (index, left) in group.children.iter().enumerate() {
        for right in &group.children[index + 1..] {
            let Some(signal) = contradicts(&left.expr, &right.expr) else {
                continue;
            };
            out.push(LintDiagnostic {
                code: "UVP-L002",
                severity: Severity::Error,
                category: Category::Correctness,
                hook_name: Some(hook_name.to_string()),
                message: format!(
                    "impossible condition: `{}` and `{}` conflict on signal `{signal}`",
                    expr_str(&left.expr),
                    expr_str(&right.expr)
                ),
                explanation: Some(format!(
                    "one operand can only be ready with `{signal}` present while the other can \
                     only be ready with it absent; the conjunction can never become ready"
                )),
                primary_span: Some(left.span),
                related_spans: vec![RelatedSpan {
                    span: right.span,
                    label: "conflicting operand".to_string(),
                }],
                proof: Some(LintProof {
                    kind: "contradiction",
                    rule: Some("signal_polarity"),
                    premise: Some(expr_str(&left.expr)),
                    conclusion: Some(expr_str(&right.expr)),
                }),
            });
        }
    }
}

fn lint_absorbed_terms(group: &SpannedExpr, hook_name: &str, out: &mut Vec<LintDiagnostic>) {
    let is_and = matches!(group.expr, Expr::And(_));
    for (index, left) in group.children.iter().enumerate() {
        for right in &group.children[index + 1..] {
            if same_expr(&left.expr, &right.expr) {
                continue;
            }
            if same_base_delays(&left.expr, &right.expr) {
                continue;
            }
            let (absorbed, dominator) = if is_and {
                match ready_implies(&left.expr, &right.expr) {
                    ProofResult::Proven(_) => (right, left),
                    ProofResult::Unknown => match ready_implies(&right.expr, &left.expr) {
                        ProofResult::Proven(_) => (left, right),
                        ProofResult::Unknown => continue,
                    },
                }
            } else {
                match ready_implies(&right.expr, &left.expr) {
                    ProofResult::Proven(_) => (right, left),
                    ProofResult::Unknown => match ready_implies(&left.expr, &right.expr) {
                        ProofResult::Proven(_) => (left, right),
                        ProofResult::Unknown => continue,
                    },
                }
            };
            out.push(LintDiagnostic {
                code: "UVP-L003",
                severity: Severity::Warning,
                category: Category::Redundancy,
                hook_name: Some(hook_name.to_string()),
                message: format!(
                    "absorbed operand in {} group: `{}` is absorbed by `{}`",
                    group_kind(group),
                    expr_str(&absorbed.expr),
                    expr_str(&dominator.expr)
                ),
                explanation: Some(if is_and {
                    "whenever the dominator is ready the absorbed operand is already ready, so it \
                     never gates the conjunction"
                        .to_string()
                } else {
                    "whenever the absorbed operand is ready the dominator is also ready, so that \
                     branch never uniquely makes the disjunction ready"
                        .to_string()
                }),
                primary_span: Some(absorbed.span),
                related_spans: vec![RelatedSpan {
                    span: dominator.span,
                    label: "dominating operand".to_string(),
                }],
                proof: Some(LintProof {
                    kind: "absorption",
                    rule: Some(if is_and {
                        "and_absorption"
                    } else {
                        "or_absorption"
                    }),
                    premise: Some(expr_str(&dominator.expr)),
                    conclusion: Some(expr_str(&absorbed.expr)),
                }),
            });
        }
    }
}

fn same_base_delays(left: &Expr, right: &Expr) -> bool {
    match (left, right) {
        (
            Expr::Delay {
                expr: left_base, ..
            },
            Expr::Delay {
                expr: right_base, ..
            },
        ) => same_expr(left_base, right_base),
        _ => false,
    }
}

fn lint_dominated_delays(group: &SpannedExpr, hook_name: &str, out: &mut Vec<LintDiagnostic>) {
    let is_and = matches!(group.expr, Expr::And(_));
    let mut delay_groups: BTreeMap<String, Vec<&SpannedExpr>> = BTreeMap::new();
    for child in &group.children {
        if let Expr::Delay { expr: base, .. } = &child.expr {
            delay_groups
                .entry(semantic_key(base))
                .or_default()
                .push(child);
        }
    }
    for (_, members) in delay_groups {
        if members.len() < 2 {
            continue;
        }
        let duration_of = |member: &&SpannedExpr| match &member.expr {
            Expr::Delay {
                duration_seconds, ..
            } => *duration_seconds,
            _ => 0,
        };
        let dominator = if is_and {
            members.iter().max_by_key(|member| duration_of(member))
        } else {
            members.iter().min_by_key(|member| duration_of(member))
        };
        let Some(dominator) = dominator else {
            continue;
        };
        let dominator_duration = duration_of(dominator);
        let is_dominated = |candidate: i64| {
            if is_and {
                candidate < dominator_duration
            } else {
                candidate > dominator_duration
            }
        };
        for dominated in &members {
            if !is_dominated(duration_of(dominated)) {
                continue;
            }
            out.push(LintDiagnostic {
                code: "UVP-L004",
                severity: Severity::Warning,
                category: Category::Temporal,
                hook_name: Some(hook_name.to_string()),
                message: format!(
                    "dominated delay in {} group: `{}` is dominated by `{}`",
                    group_kind(group),
                    expr_str(&dominated.expr),
                    expr_str(&dominator.expr)
                ),
                explanation: Some(if is_and {
                    "the conjunction only becomes ready after the longest delay, so the shorter \
                     delay on the same operand is redundant"
                        .to_string()
                } else {
                    "the disjunction becomes ready at the earliest branch, so the longer delay on \
                     the same operand never uniquely fires"
                        .to_string()
                }),
                primary_span: Some(dominated.span),
                related_spans: vec![RelatedSpan {
                    span: dominator.span,
                    label: "dominating delay".to_string(),
                }],
                proof: Some(if is_and {
                    LintProof {
                        kind: "ready_implication",
                        rule: Some("delay_dominance"),
                        premise: Some(expr_str(&dominator.expr)),
                        conclusion: Some(expr_str(&dominated.expr)),
                    }
                } else {
                    LintProof {
                        kind: "ready_implication",
                        rule: Some("delay_dominance"),
                        premise: Some(expr_str(&dominated.expr)),
                        conclusion: Some(expr_str(&dominator.expr)),
                    }
                }),
            });
        }
    }
}

fn lint_dead_or_branches(group: &SpannedExpr, hook_name: &str, out: &mut Vec<LintDiagnostic>) {
    for branch in &group.children {
        if !provably_impossible(&branch.expr) {
            continue;
        }
        out.push(LintDiagnostic {
            code: "UVP-L005",
            severity: Severity::Warning,
            category: Category::Correctness,
            hook_name: Some(hook_name.to_string()),
            message: format!(
                "dead OR branch: `{}` can never become ready",
                expr_str(&branch.expr)
            ),
            explanation: Some(
                "the branch contains a locally provable contradiction and never contributes to \
                 the disjunction's readiness"
                    .to_string(),
            ),
            primary_span: Some(branch.span),
            related_spans: Vec::new(),
            proof: Some(LintProof {
                kind: "contradiction",
                rule: Some("impossible_branch"),
                premise: Some(expr_str(&branch.expr)),
                conclusion: None,
            }),
        });
    }
}

fn lint_excessive_boolean_depth(root: &SpannedExpr, hook_name: &str) -> LintDiagnostic {
    let depth = boolean_depth(&root.expr);
    LintDiagnostic {
        code: "UVP-L006",
        severity: Severity::Warning,
        category: Category::Maintainability,
        hook_name: Some(hook_name.to_string()),
        message: format!(
            "boolean nesting depth {depth} exceeds the maintainability budget of \
             {MAX_LINT_BOOLEAN_DEPTH}"
        ),
        explanation: Some(
            "deeply nested boolean conditions are hard to review; this is a maintainability \
             budget, unrelated to the parser's resource depth limit"
                .to_string(),
        ),
        primary_span: Some(root.span),
        related_spans: Vec::new(),
        proof: None,
    }
}

fn lint_excessive_operand_count(group: &SpannedExpr, hook_name: &str) -> LintDiagnostic {
    LintDiagnostic {
        code: "UVP-L007",
        severity: Severity::Warning,
        category: Category::Maintainability,
        hook_name: Some(hook_name.to_string()),
        message: format!(
            "{} group has {} operands, exceeding the maintainability budget of \
             {MAX_LINT_BOOLEAN_OPERANDS}",
            group_kind(group),
            group.children.len()
        ),
        explanation: Some(
            "a very large boolean group usually encodes too much history into a single hook; \
             consider splitting it"
                .to_string(),
        ),
        primary_span: Some(group.span),
        related_spans: Vec::new(),
        proof: None,
    }
}

pub fn lint_yaml_ambiguous_scalars(raw: &str) -> Vec<LintDiagnostic> {
    let mut out = Vec::new();
    let mut block_parent_indent: Option<usize> = None;
    let mut flow_depth = 0usize;
    for (line_number, line) in raw.lines().enumerate() {
        let indent = line.bytes().take_while(|&b| b == b' ').count();
        let trimmed = line.trim();
        if let Some(parent_indent) = block_parent_indent {
            if trimmed.is_empty() || indent > parent_indent {
                continue;
            }
            block_parent_indent = None;
        }
        let stripped = strip_yaml_comment(line).trim();
        if stripped.is_empty() {
            continue;
        }
        if flow_depth == 0 && starts_block_scalar(stripped) {
            let candidate = strip_sequence_prefixes(stripped).trim();
            if let Some((key, _)) = split_yaml_entry(candidate) {
                scan_yaml_key(key, line_number + 1, &mut out);
                let content_offset = stripped.len() - strip_sequence_prefixes(stripped).len();
                block_parent_indent = Some(indent + content_offset);
            } else {
                block_parent_indent = Some(indent);
            }
            continue;
        }
        if flow_depth > 0 {
            scan_multiline_flow_line(stripped, line_number + 1, &mut out);
        } else {
            scan_yaml_fragment(stripped, line_number + 1, &mut out);
        }
        flow_depth = advance_flow_depth(flow_depth, stripped);
    }
    out
}

fn advance_flow_depth(mut depth: usize, line: &str) -> usize {
    let mut quotes = QuoteState::default();
    for &byte in line.as_bytes() {
        if quotes.step(byte) {
            continue;
        }
        match byte {
            b'{' | b'[' => depth += 1,
            b'}' | b']' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    depth
}

fn scan_multiline_flow_line(fragment: &str, line_number: usize, out: &mut Vec<LintDiagnostic>) {
    let mut current = fragment.trim();
    while !current.is_empty() {
        if let Some(inner) = strip_flow_delimiters(current) {
            for item in split_flow_items(inner) {
                if !item.is_empty() {
                    scan_yaml_fragment(item, line_number, out);
                }
            }
            return;
        }
        if current.starts_with(['[', '{']) && flow_balance(current) > 0 {
            current = current[1..].trim();
            continue;
        }
        if current.ends_with([']', '}']) && flow_balance(current) < 0 {
            current = current[..current.len() - 1].trim();
            continue;
        }
        break;
    }
    if current.is_empty() {
        return;
    }
    for item in split_flow_items(current) {
        if !item.is_empty() {
            scan_yaml_fragment(item, line_number, out);
        }
    }
}

fn flow_balance(text: &str) -> isize {
    let mut quotes = QuoteState::default();
    let mut depth = 0isize;
    for &byte in text.as_bytes() {
        if quotes.step(byte) {
            continue;
        }
        match byte {
            b'{' | b'[' => depth += 1,
            b'}' | b']' => depth -= 1,
            _ => {}
        }
    }
    depth
}

fn starts_block_scalar(stripped: &str) -> bool {
    let candidate = strip_sequence_prefixes(stripped).trim();
    let rhs = match split_yaml_entry(candidate) {
        Some((_, value)) => value,
        None => candidate,
    };
    is_block_scalar_indicator(rhs)
}

fn is_block_scalar_indicator(value: &str) -> bool {
    let Some(rest) = value.strip_prefix(['|', '>']) else {
        return false;
    };
    if rest.is_empty() {
        return true;
    }
    let mut saw_chomp = false;
    let mut saw_indent = false;
    for ch in rest.chars() {
        match ch {
            '+' | '-' if !saw_chomp => saw_chomp = true,
            '1'..='9' if !saw_indent => saw_indent = true,
            _ => return false,
        }
    }
    true
}

#[derive(Default)]
struct QuoteState {
    in_single: bool,
    in_double: bool,
    escaped: bool,
}

impl QuoteState {
    fn step(&mut self, byte: u8) -> bool {
        if self.in_double {
            if self.escaped {
                self.escaped = false;
            } else if byte == b'\\' {
                self.escaped = true;
            } else if byte == b'"' {
                self.in_double = false;
            }
            return true;
        }
        if self.in_single {
            if byte == b'\'' {
                self.in_single = false;
            }
            return true;
        }
        match byte {
            b'"' => {
                self.in_double = true;
                true
            }
            b'\'' => {
                self.in_single = true;
                true
            }
            _ => false,
        }
    }
}

fn strip_yaml_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut quotes = QuoteState::default();
    for (index, &byte) in bytes.iter().enumerate() {
        if quotes.step(byte) {
            continue;
        }
        if byte == b'#' && (index == 0 || bytes[index - 1].is_ascii_whitespace()) {
            return &line[..index];
        }
    }
    line
}

fn strip_sequence_prefixes(mut fragment: &str) -> &str {
    loop {
        fragment = fragment.trim_start();
        if let Some(rest) = fragment
            .strip_prefix("- ")
            .or_else(|| fragment.strip_prefix("-\t"))
        {
            fragment = rest;
        } else {
            return fragment;
        }
    }
}

fn scan_yaml_fragment(fragment: &str, line_number: usize, out: &mut Vec<LintDiagnostic>) {
    let fragment = strip_sequence_prefixes(fragment).trim();
    if fragment.is_empty() {
        return;
    }
    if let Some(inner) = strip_flow_delimiters(fragment) {
        for item in split_flow_items(inner) {
            scan_yaml_fragment(item, line_number, out);
        }
        return;
    }
    if fragment.starts_with(['[', '{']) {
        scan_multiline_flow_line(fragment, line_number, out);
        return;
    }
    if let Some((key, value)) = split_yaml_entry(fragment) {
        if scan_yaml_key(key, line_number, out) {
            return;
        }
        scan_yaml_value(value, line_number, out);
        return;
    }
    scan_bare_scalar(fragment, line_number, out);
}

fn scan_yaml_key(key: &str, line_number: usize, out: &mut Vec<LintDiagnostic>) -> bool {
    if key == "<<" {
        out.push(yaml_scalar_diagnostic("merge key", "<<", line_number));
        return true;
    }
    scan_bare_scalar(key, line_number, out);
    false
}

fn scan_bare_scalar(text: &str, line_number: usize, out: &mut Vec<LintDiagnostic>) {
    if let Some(token) = single_bare_scalar(text) {
        if let Some(kind) = ambiguous_scalar_kind(token) {
            out.push(yaml_scalar_diagnostic(kind, token, line_number));
        }
    }
}

fn scan_yaml_value(value: &str, line_number: usize, out: &mut Vec<LintDiagnostic>) {
    let value = value.trim();
    if let Some(inner) = strip_flow_delimiters(value) {
        for item in split_flow_items(inner) {
            scan_yaml_fragment(item, line_number, out);
        }
        return;
    }
    if value.starts_with(['[', '{']) {
        scan_multiline_flow_line(value, line_number, out);
        return;
    }
    scan_bare_scalar(value, line_number, out);
}

fn strip_flow_delimiters(fragment: &str) -> Option<&str> {
    let wrapped = (fragment.starts_with('{') && fragment.ends_with('}'))
        || (fragment.starts_with('[') && fragment.ends_with(']'));
    if wrapped {
        Some(&fragment[1..fragment.len() - 1])
    } else {
        None
    }
}

fn split_flow_items(inner: &str) -> Vec<&str> {
    let mut items = Vec::new();
    let bytes = inner.as_bytes();
    let mut quotes = QuoteState::default();
    let mut depth = 0usize;
    let mut start = 0usize;
    for (index, &byte) in bytes.iter().enumerate() {
        if quotes.step(byte) {
            continue;
        }
        match byte {
            b'{' | b'[' => depth += 1,
            b'}' | b']' => depth = depth.saturating_sub(1),
            b',' if depth == 0 => {
                items.push(inner[start..index].trim());
                start = index + 1;
            }
            _ => {}
        }
    }
    items.push(inner[start..].trim());
    items
}

fn split_yaml_entry(line: &str) -> Option<(&str, &str)> {
    let bytes = line.as_bytes();
    let mut quotes = QuoteState::default();
    let mut depth = 0usize;
    for (index, &byte) in bytes.iter().enumerate() {
        if quotes.step(byte) {
            continue;
        }
        match byte {
            b'{' | b'[' => depth += 1,
            b'}' | b']' => depth = depth.saturating_sub(1),
            b':' if depth == 0 && bytes.get(index + 1).is_none_or(|b| b.is_ascii_whitespace()) => {
                let key = line[..index].trim();
                let value = line[index + 1..].trim();
                if key.is_empty() {
                    return None;
                }
                return Some((key, value));
            }
            _ => {}
        }
    }
    None
}

fn single_bare_scalar(value: &str) -> Option<&str> {
    let value = value.trim();
    if value.is_empty()
        || value.starts_with('\'')
        || value.starts_with('"')
        || value.chars().any(char::is_whitespace)
    {
        return None;
    }
    Some(value)
}

fn ambiguous_scalar_kind(token: &str) -> Option<&'static str> {
    let lower_token = token.to_ascii_lowercase();
    if matches!(
        lower_token.as_str(),
        "y" | "yes" | "on" | "n" | "no" | "off"
    ) {
        return Some("yaml-1.1 boolean word");
    }
    let body = token.strip_prefix(['+', '-']).unwrap_or(token);
    let lower = body.to_ascii_lowercase();
    if matches!(lower.as_str(), ".inf" | ".nan") {
        return Some("non-finite float literal");
    }
    if body.len() > 2
        && (body.starts_with("0b") || body.starts_with("0B"))
        && body[2..].chars().all(|ch| ch == '0' || ch == '1')
    {
        return Some("binary-prefixed integer");
    }
    if body.len() > 2
        && (body.starts_with("0o") || body.starts_with("0O"))
        && body[2..].chars().all(|ch| matches!(ch, '0'..='7'))
    {
        return Some("octal-prefixed integer");
    }
    if body.len() > 1 && body.starts_with('0') && body[1..].chars().all(|ch| ch.is_ascii_digit()) {
        return Some("leading-zero integer");
    }
    let mut chars = body.chars();
    if let Some(first) = chars.next() {
        if first.is_ascii_digit()
            && body.contains('_')
            && body.chars().all(|ch| ch.is_ascii_digit() || ch == '_')
            && !body.starts_with('_')
            && !body.ends_with('_')
        {
            return Some("underscore-grouped integer");
        }
    }
    None
}

fn yaml_scalar_diagnostic(kind: &'static str, token: &str, line: usize) -> LintDiagnostic {
    LintDiagnostic {
        code: "UVP-L030",
        severity: Severity::Warning,
        category: Category::Maintainability,
        hook_name: None,
        message: format!("ambiguous YAML scalar `{token}` ({kind}) on line {line}"),
        explanation: Some(
            "bare scalars of this shape resolve differently across the track loaders \
             (leading zero / base prefix / underscores / YAML 1.1 boolean words / non-finite \
             floats / merge keys), so the same document can silently derive different \
             definition identities per track; quote the value to pin its form"
                .to_string(),
        ),
        primary_span: None,
        related_spans: Vec::new(),
        proof: None,
    }
}
