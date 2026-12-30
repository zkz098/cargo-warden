//! Tree-sitter-based Cognitive Complexity analyzer for CUDA (`.cu`, `.cuh`).
//!
//! Follows the same SonarSource Cognitive Complexity rules as the Rust analyzer:
//! - Structural increments (+1 + nesting) for `if`, `switch`, `for`, range-`for`,
//!   `while`, `do-while`, ternary `?:`, and `catch`.
//! - Flat +1 increments for `else if`, `else`, and `goto`.
//! - Nesting increments for control structures and lambdas.
//! - Boolean operator sequence transitions (`&&` / `||`).

use super::ComplexityReport;
use anyhow::{Context, Result, anyhow};
use std::path::Path;
use tree_sitter::{Node, Parser};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BoolOpKind {
    And,
    Or,
}

struct CudaComplexityCalculator<'a> {
    source: &'a str,
    score: usize,
    nesting: usize,
    max_nesting: usize,
    is_else_if: bool,
    last_bool_op: Option<BoolOpKind>,
}

impl<'a> CudaComplexityCalculator<'a> {
    fn new(source: &'a str) -> Self {
        Self {
            source,
            score: 0,
            nesting: 0,
            max_nesting: 0,
            is_else_if: false,
            last_bool_op: None,
        }
    }

    fn enter_nesting(&mut self) {
        self.nesting += 1;
        if self.nesting > self.max_nesting {
            self.max_nesting = self.nesting;
        }
    }

    fn exit_nesting(&mut self) {
        self.nesting -= 1;
    }

    fn visit_with_fresh_bool_op(&mut self, node: Node<'_>) {
        let old = self.last_bool_op.take();
        self.visit_node(node);
        self.last_bool_op = old;
    }

    fn visit_children(&mut self, node: Node<'_>) {
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            self.visit_node(child);
        }
    }

    fn visit_nested_body(&mut self, body: Option<Node<'_>>) {
        self.enter_nesting();
        if let Some(b) = body {
            self.visit_node(b);
        }
        self.exit_nesting();
    }

    fn visit_node(&mut self, node: Node<'_>) {
        match node.kind() {
            "if_statement" => self.visit_if_statement(node),
            "switch_statement" | "while_statement" | "do_statement" => {
                self.visit_cond_body_stmt(node);
            }
            "for_statement" | "for_range_loop" => self.visit_for_stmt(node),
            "conditional_expression" => self.visit_ternary(node),
            "catch_clause" => {
                self.score += 1 + self.nesting;
                self.visit_nested_body(node.child_by_field_name("body"));
            }
            "goto_statement" => self.score += 1,
            "lambda_expression" => self.visit_nested_body(node.child_by_field_name("body")),
            "binary_expression" => self.visit_binary_expression(node),
            "call_expression" => self.visit_call_expression(node),
            _ => self.visit_children(node),
        }
    }

    fn visit_if_statement(&mut self, node: Node<'_>) {
        if self.is_else_if {
            self.score += 1;
            self.is_else_if = false;
        } else {
            self.score += 1 + self.nesting;
        }

        if let Some(cond) = node.child_by_field_name("condition") {
            self.visit_with_fresh_bool_op(cond);
        }
        self.visit_nested_body(node.child_by_field_name("consequence"));

        if let Some(alt) = node.child_by_field_name("alternative") {
            self.visit_else_clause(alt);
        }
    }

    fn visit_else_clause(&mut self, alt: Node<'_>) {
        let target = if alt.kind() == "else_clause" {
            first_non_comment_named_child(alt)
        } else {
            Some(alt)
        };
        let Some(stmt) = target else {
            return;
        };
        if stmt.kind() == "if_statement" {
            self.is_else_if = true;
            self.visit_if_statement(stmt);
        } else {
            self.score += 1;
            self.visit_nested_body(Some(stmt));
        }
    }

    fn visit_cond_body_stmt(&mut self, node: Node<'_>) {
        self.score += 1 + self.nesting;
        if let Some(cond) = node.child_by_field_name("condition") {
            self.visit_with_fresh_bool_op(cond);
        }
        self.visit_nested_body(node.child_by_field_name("body"));
    }

    fn visit_for_stmt(&mut self, node: Node<'_>) {
        self.score += 1 + self.nesting;
        for field in ["initializer", "condition", "update", "right"] {
            if let Some(part) = node.child_by_field_name(field) {
                self.visit_with_fresh_bool_op(part);
            }
        }
        self.visit_nested_body(node.child_by_field_name("body"));
    }

    fn visit_ternary(&mut self, node: Node<'_>) {
        self.score += 1 + self.nesting;
        if let Some(cond) = node.child_by_field_name("condition") {
            self.visit_with_fresh_bool_op(cond);
        }
        self.enter_nesting();
        if let Some(cons) = node.child_by_field_name("consequence") {
            self.visit_node(cons);
        }
        if let Some(alt) = node.child_by_field_name("alternative") {
            self.visit_node(alt);
        }
        self.exit_nesting();
    }

    fn visit_binary_expression(&mut self, node: Node<'_>) {
        let op_kind =
            node.child_by_field_name("operator")
                .and_then(|op| match node_text(self.source, op) {
                    "&&" => Some(BoolOpKind::And),
                    "||" => Some(BoolOpKind::Or),
                    _ => None,
                });

        let Some(op) = op_kind else {
            self.visit_children(node);
            return;
        };

        if let Some(left) = node.child_by_field_name("left") {
            self.visit_node(left);
        }
        if self.last_bool_op != Some(op) {
            self.score += 1;
            self.last_bool_op = Some(op);
        }
        if let Some(right) = node.child_by_field_name("right") {
            self.visit_node(right);
        }
    }

    fn visit_call_expression(&mut self, node: Node<'_>) {
        if let Some(func) = node.child_by_field_name("function") {
            self.visit_node(func);
        }
        if let Some(args) = node.child_by_field_name("arguments") {
            self.visit_with_fresh_bool_op(args);
        }
    }
}

fn node_text<'a>(source: &'a str, node: Node<'_>) -> &'a str {
    node.utf8_text(source.as_bytes()).unwrap_or("")
}

fn first_non_comment_named_child(node: Node<'_>) -> Option<Node<'_>> {
    let mut cursor = node.walk();
    node.named_children(&mut cursor)
        .find(|c| c.kind() != "comment")
}

fn find_function_declarator(start: Node<'_>) -> Option<Node<'_>> {
    let mut curr = start;
    loop {
        if curr.kind() == "function_declarator" {
            return Some(curr);
        }
        if let Some(inner) = curr.child_by_field_name("declarator") {
            curr = inner;
            continue;
        }
        if matches!(
            curr.kind(),
            "pointer_declarator" | "reference_declarator" | "parenthesized_declarator"
        ) && let Some(inner) = first_non_comment_named_child(curr)
        {
            curr = inner;
            continue;
        }
        return None;
    }
}

fn count_parameters(source: &str, func_decl: Node<'_>) -> usize {
    let Some(param_list) = func_decl.child_by_field_name("parameters") else {
        return 0;
    };
    let mut cursor = param_list.walk();
    let params: Vec<Node<'_>> = param_list
        .named_children(&mut cursor)
        .filter(|c| {
            matches!(
                c.kind(),
                "parameter_declaration"
                    | "optional_parameter_declaration"
                    | "variadic_parameter_declaration"
                    | "variadic_parameter"
            )
        })
        .collect();

    if params.len() == 1
        && params[0].kind() == "parameter_declaration"
        && params[0].child_by_field_name("declarator").is_none()
        && node_text(source, params[0]).trim() == "void"
    {
        return 0;
    }
    params.len()
}

fn record_function_definition(
    path: &Path,
    source: &str,
    node: Node<'_>,
    reports: &mut Vec<ComplexityReport>,
) {
    let Some(decl_root) = node.child_by_field_name("declarator") else {
        return;
    };
    let Some(func_decl) = find_function_declarator(decl_root) else {
        return;
    };
    let Some(body) = node.child_by_field_name("body") else {
        return;
    };

    let name_node = func_decl
        .child_by_field_name("declarator")
        .unwrap_or(func_decl);
    let function_name = node_text(source, name_node).trim().to_string();
    let line = name_node.start_position().row + 1;
    let fn_start = node.start_position().row;
    let fn_end = node.end_position().row;
    let line_count = fn_end.saturating_sub(fn_start) + 1;
    let param_count = count_parameters(source, func_decl);

    let mut calc = CudaComplexityCalculator::new(source);
    calc.visit_node(body);

    tracing::trace!(
        function = %function_name,
        line,
        score = calc.score,
        line_count,
        max_nesting = calc.max_nesting,
        param_count,
        "cuda function metrics calculated"
    );

    reports.push(ComplexityReport {
        file: path.to_path_buf(),
        function_name,
        line,
        score: calc.score,
        line_count,
        max_nesting: calc.max_nesting,
        param_count,
    });
}

fn collect_functions(
    path: &Path,
    source: &str,
    node: Node<'_>,
    reports: &mut Vec<ComplexityReport>,
) {
    if node.kind() == "function_definition" {
        record_function_definition(path, source, node, reports);
    }
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        if child.kind() != "lambda_expression" {
            collect_functions(path, source, child, reports);
        }
    }
}

/// Analyze CUDA source text and return per-function complexity metrics.
pub(crate) fn analyze_cuda_source(path: &Path, source: &str) -> Result<Vec<ComplexityReport>> {
    tracing::debug!(path = %path.display(), "analyzing CUDA file for cognitive complexity");
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_cuda::LANGUAGE.into())
        .context("Failed to load tree-sitter CUDA grammar")?;
    let tree = parser
        .parse(source, None)
        .ok_or_else(|| anyhow!("Failed to parse CUDA syntax in {}", path.display()))?;

    let mut reports = Vec::new();
    collect_functions(path, source, tree.root_node(), &mut reports);
    Ok(reports)
}
