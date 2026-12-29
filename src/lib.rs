//! PowerShell parser plugin — full-parse mode.
//!
//! Handles `.ps1`, `.psm1`, `.psd1` files.
//! The plugin parses source with tree-sitter-powershell inside Rust/Wasm.

use intentumdiff_plugin_sdk::{
    cst::CstNode,
    hash::structural_hash_with_memo,
    tree::{SemanticNode, SemanticNodeBuilder},
};

wit_bindgen::generate!({
    path: "wit/plugin.wit",
    world: "parser-plugin",
});

use crate::exports::intentdiff::plugin::parser::ExamplePair;
use crate::exports::intentdiff::plugin::parser::Guest;
use crate::exports::intentdiff::plugin::parser::LanguageInfoRecord;
use crate::exports::intentdiff::plugin::parser::ParserMode;

const PLUGIN_METADATA: &str = include_str!("../plugin_metadata.info");

fn language_info_for(ids: Vec<String>) -> Vec<LanguageInfoRecord> {
    let metadata = intentumdiff_plugin_sdk::metadata::parse_plugin_metadata(PLUGIN_METADATA);
    ids.into_iter()
        .map(|language_id| {
            let info = metadata.language_or_default(&language_id);
            LanguageInfoRecord {
                language_id: info.language_id,
                language_name: info.language_name,
                language_short_name: info.language_short_name,
                monaco_language: info.monaco_language,
                default_filename: info.default_filename,
                language_file_extensions: info.language_file_extensions,
                author: metadata.author().to_string(),
                plugin_version: metadata.plugin_version().to_string(),
                last_updated: metadata.last_updated().to_string(),
            }
        })
        .collect()
}
struct PowerShellParser;

const TRIVIA: &[&str] = &["comment", "whitespace"];

const SEMANTIC_TYPES: &[&str] = &[
    // Root
    "program",
    // Definitions
    "function_statement",
    "class_statement",
    "enum_statement",
    "method_statement",
    "class_property_definition",
    // Parameters
    "param_block",
    "parameter",
    // Statements
    "assignment_statement",
    "if_statement",
    "foreach_statement",
    "for_statement",
    "while_statement",
    "do_while_statement",
    "do_until_statement",
    "switch_statement",
    "try_statement",
    "catch_clause",
    "finally_clause",
    "trap_statement",
    "return_statement",
    "throw_statement",
    "break_statement",
    "continue_statement",
    // What the grammar calls `return`, `break`, `continue`, `throw` and `exit`.
    "flow_control_statement",
    "do_statement",
    "pipeline_statement",
    "command",
    // Expressions
    "variable",
    "string_literal",
    // tree-sitter-powershell numeric kinds (issue #8). `integer_literal` wraps
    // decimal/hexadecimal digits and keeps its source text as the label; without it
    // `return 1` -> `return 2` pruned to an empty array_literal_expression.
    // (`$true`/`$false` are `variable` leaves and already survive.)
    "integer_literal",
    "real_literal",
    "array_literal_expression",
    "hash_literal_expression",
    "invocation_expression",
    "member_access",
    "element_access",
    "type_literal",
    // Named operator leaves (issue #8): `-lt` -> `-gt` must not collapse to the
    // operand wrappers. Arithmetic/logical operators are anonymous tokens here.
    "comparison_operator",
    "assignement_operator",
    "format_operator",
    "file_redirection_operator",
    "merging_redirection_operator",
    // Names: of a class, property, method or member (`$x.Name`), of a type (`[int]`), of a
    // command parameter (`-Force`), and an argument without quotes (`Get-Item name`).
    "simple_name",
    "type_identifier",
    "command_parameter",
    "generic_token",
    "block_name",
    // Attributes & data
    "attribute",
    "script_block",
];

fn is_semantic(node_type: &str) -> bool {
    SEMANTIC_TYPES.contains(&node_type)
}

fn label_for(node: &CstNode) -> String {
    if node.is_leaf() {
        return node.text_or_empty().to_string();
    }
    // Literal containers label with their captured source text (SDK-shared, issue #47).
    if let Some(label) = intentumdiff_plugin_sdk::ts_convert::literal_label(node) {
        return label;
    }
    match node.node_type.as_str() {
        "function_statement" | "method_statement" => {
            for child in &node.children {
                if child.node_type == "function_name"
                    || child.node_type == "simple_name"
                    || child.node_type == "identifier"
                {
                    return child.text_or_empty().to_string();
                }
            }
        }
        "class_statement" | "enum_statement" => {
            for child in &node.children {
                if child.node_type == "simple_name"
                    || child.node_type == "identifier"
                    || child.node_type == "type_identifier"
                {
                    return child.text_or_empty().to_string();
                }
            }
        }
        "class_property_definition" | "script_parameter" | "class_method_parameter" => {
            for child in &node.children {
                if child.node_type == "variable" {
                    return child.text_or_empty().to_string();
                }
            }
        }
        "command" => {
            // First word/identifier is the command name
            for child in &node.children {
                if child.node_type == "command_name"
                    || child.node_type == "identifier"
                    || child.node_type == "word"
                {
                    return child.text_or_empty().to_string();
                }
            }
        }
        _ => {}
    }
    for child in &node.children {
        if child.node_type == "identifier" || child.node_type == "word" {
            return child.text_or_empty().to_string();
        }
    }
    node.node_type.clone()
}

fn is_class_like(node_type: &str) -> bool {
    matches!(node_type, "class_statement" | "enum_statement")
}

fn is_method_like(node_type: &str) -> bool {
    matches!(node_type, "function_statement" | "method_statement")
}

fn convert(
    node: &CstNode,
    id_prefix: &str,
    parent_class: Option<&str>,
    memo: &mut std::collections::HashMap<usize, String>,
) -> Option<SemanticNode> {
    convert_semantic_classed(
        node,
        id_prefix,
        parent_class,
        memo,
        &|t| TRIVIA.contains(&t),
        &is_semantic,
        &is_class_like,
        &is_method_like,
        &label_for,
    )
}



use intentumdiff_plugin_sdk::ts_convert::{convert_semantic_classed, node_to_cst};

/// Deepest tree-sitter tree the recursive CST conversion will walk. Some inputs nest one
/// level per character or line (`[[[[`, `((((`), and a few thousand levels overflow the
/// stack, which in the Wasm sandbox is a trap rather than an error. Real files nest far less.
const MAX_TREE_DEPTH: usize = 256;

/// Deepest JSON nesting the host reads back from a plugin (serde_json's default recursion
/// limit). A deeper tree is reported as an error envelope instead of output the host rejects.
const MAX_OUTPUT_JSON_DEPTH: usize = 128;

/// Grammar levels that only mean something when they hold more than one operand.
///
/// The grammar has one node per precedence level, so the lone `1` in `$a = 1` sits under eleven
/// of them. Sixty JSON levels are soon used up that way: two nested script blocks around an
/// ordinary command were deeper than the host reads, and the file could not be reviewed.
fn is_expression_level(kind: &str) -> bool {
    const LEVELS: &[&str] = &[
        "logical", "bitwise", "comparison", "additive", "multiplicative", "format", "range",
    ];
    if matches!(
        kind,
        "pipeline_chain"
            | "left_assignment_expression"
            | "array_literal_expression"
            | "unary_expression"
            | "script_block_body"
            | "argument_expression"
    ) {
        return true;
    }
    kind.strip_suffix("_argument_expression")
        .or_else(|| kind.strip_suffix("_expression"))
        .is_some_and(|level| LEVELS.contains(&level))
}

/// Put the only operand in the place of a level that adds nothing to it, and give a method the
/// name the engine has for it. The spans have to be
/// equal for the first: then the level has no token of its own, such as the `-` of `-$x` or the `,` of `,1`.
fn simplify(mut node: CstNode) -> CstNode {
    node.children = node.children.into_iter().map(simplify).collect();
    // The engine knows a method of a class under this name.
    if node.node_type == "class_method_definition" {
        node.node_type = "method_statement".to_string();
    }
    let span = |n: &CstNode| (n.start_line, n.start_col, n.end_line, n.end_col);
    if is_expression_level(&node.node_type)
        && node.children.len() == 1
        && span(&node) == span(&node.children[0])
    {
        return node.children.remove(0);
    }
    node
}

fn error_envelope(message: &str) -> String {
    serde_json::json!({ "error": message }).to_string()
}

/// Depth of the tree-sitter tree, measured without recursion.
fn tree_depth(root: tree_sitter::Node<'_>) -> usize {
    let mut cursor = root.walk();
    let (mut depth, mut max) = (1usize, 1usize);
    loop {
        if cursor.goto_first_child() {
            depth += 1;
            max = max.max(depth);
            continue;
        }
        loop {
            if cursor.goto_next_sibling() {
                break;
            }
            if !cursor.goto_parent() {
                return max;
            }
            depth -= 1;
        }
    }
}

/// Nesting depth of serialised JSON (strings skipped).
fn json_depth(text: &str) -> usize {
    let (mut depth, mut max, mut in_string, mut escaped) = (0usize, 0usize, false, false);
    for byte in text.bytes() {
        if in_string {
            match byte {
                _ if escaped => escaped = false,
                b'\\' => escaped = true,
                b'"' => in_string = false,
                _ => {}
            }
        } else {
            match byte {
                b'"' => in_string = true,
                b'[' | b'{' => {
                    depth += 1;
                    max = max.max(depth);
                }
                b']' | b'}' => depth = depth.saturating_sub(1),
                _ => {}
            }
        }
    }
    max
}

fn bounded_output(json: String) -> String {
    let depth = json_depth(&json);
    if depth > MAX_OUTPUT_JSON_DEPTH {
        return error_envelope(&format!(
            "PowerShell semantic tree nests {depth} JSON levels deep (limit {MAX_OUTPUT_JSON_DEPTH})"
        ));
    }
    json
}

fn parse_source(source: &str) -> Result<CstNode, String> {
    let mut parser = tree_sitter::Parser::new();
    let lang = tree_sitter_powershell::LANGUAGE.into();
    parser
        .set_language(&lang)
        .map_err(|_| "Failed to load PowerShell grammar".to_string())?;
    let tree = parser
        .parse(source, None)
        .ok_or_else(|| "Parse failed".to_string())?;
    let depth = tree_depth(tree.root_node());
    if depth > MAX_TREE_DEPTH {
        return Err(format!("PowerShell syntax tree nests {depth} levels deep (limit {MAX_TREE_DEPTH})"));
    }
    Ok(simplify(node_to_cst(tree.root_node(), source.as_bytes())))
}

/// The tree for empty or whitespace-only input: the grammar's root with no children. The
/// SDK conformance suite requires a real tree here, not an error envelope.
fn empty_root(root: &CstNode) -> SemanticNode {
    SemanticNodeBuilder::new(
        "0",
        &root.node_type,
        &root.node_type,
        root.start_line,
        root.start_col,
        root.end_line,
        root.end_col,
        "",
    )
    .build()
}

fn process_impl(source: &str) -> String {
    let root: CstNode = match parse_source(source) {
        Ok(n) => n,
        Err(e) => return error_envelope(&e),
    };
    let mut memo: std::collections::HashMap<usize, String> = std::collections::HashMap::new();
    let sem = match convert(&root, "0", None, &mut memo) {
        Some(n) => n,
        None if source.trim().is_empty() => empty_root(&root),
        None => return r#"{"error":"Empty semantic tree"}"#.to_string(),
    };
    match serde_json::to_string(&sem) {
        Ok(s) => bounded_output(s),
        Err(e) => format!(r#"{{"error":"Serialisation error: {}"}}"#, e),
    }
}

impl Guest for PowerShellParser {
    fn get_parser_mode() -> ParserMode {
        ParserMode::FullParse
    }
    fn grammar_id() -> String {
        "powershell".to_string()
    }
    fn detect_language(filename: String, _content: String) -> String {
        let lower = filename.to_lowercase();
        if lower.ends_with(".ps1") || lower.ends_with(".psm1") || lower.ends_with(".psd1") {
            return "powershell".to_string();
        }
        String::new()
    }
    fn preprocess_source(source: String) -> String {
        source
    }
    fn example(_language: String) -> ExamplePair {
        ExamplePair {
            old: "function Greet($Name) {\n    Write-Host \"Hello, $Name\"\n}\n\nfunction Add-Numbers($A, $B) {\n    return $A + $B\n}\n".to_string(),
            new: "function Greet {\n    param(\n        [string]$Name = 'World'\n    )\n    Write-Host \"Hello, $Name!\"\n}\n\nfunction Add-Numbers {\n    param(\n        [int]$A,\n        [int]$B\n    )\n    return $A + $B\n}\n\nfunction Multiply-Numbers {\n    param(\n        [int]$A,\n        [int]$B\n    )\n    return $A * $B\n}\n".to_string(),
        }
    }
    fn process(input: String, _language: String, _filename: String) -> String {
        process_impl(&input)
    }
    fn trivia_node_types() -> Vec<String> {
        TRIVIA.iter().map(|s| s.to_string()).collect()
    }
    fn language_ids() -> Vec<String> {
        vec!["powershell".to_string()]
    }
    fn language_info() -> Vec<LanguageInfoRecord> {
        language_info_for(Self::language_ids())
    }
    fn priority() -> i32 {
        0
    }
}

export!(PowerShellParser);

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn compliance_process(source: &str) -> String {
        PowerShellParser::process(source.to_string(), "powershell".to_string(), String::new())
    }

    fn compliance_detect(filename: &str, content: &str) -> String {
        PowerShellParser::detect_language(filename.to_string(), content.to_string())
    }

    intentumdiff_plugin_sdk::plugin_compliance_tests! {
        process: compliance_process,
        detect_fn: compliance_detect,
        detect_cases: [
            ("example.ps1", "", "powershell"),
            ("example.psm1", "", "powershell"),
            ("example.psd1", "", "powershell"),
            ("notes.unrecognised-extension", "", ""),
        ],
        grammar_id: "powershell",
        language_ids: ["powershell"],
        samples: [
            &PowerShellParser::example("powershell".to_string()).old,
            &PowerShellParser::example("powershell".to_string()).new,
        ],
        exported_grammar_id: PowerShellParser::grammar_id,
        exported_language_ids: PowerShellParser::language_ids,
    }
    use crate::exports::intentdiff::plugin::parser::Guest;
    use intentumdiff_plugin_sdk::testing as t;

    #[test]
    fn grammar_id_nonempty() {
        assert!(!PowerShellParser::grammar_id().is_empty());
    }

    #[test]
    fn language_ids_contain_grammar_id() {
        let gid = PowerShellParser::grammar_id();
        let ids = PowerShellParser::language_ids();
        assert!(
            ids.contains(&gid),
            "language_ids {:?} must contain {:?}",
            ids,
            gid
        );
    }

    #[test]
    fn detect_language_known_ext() {
        let r = PowerShellParser::detect_language("test.ps1".to_string(), "".to_string());
        assert_eq!(r.as_str(), "powershell");
    }

    #[test]
    fn detect_language_unknown_ext() {
        let r = PowerShellParser::detect_language(
            "test.xyz_notareal_ext_9z8y".to_string(),
            "".to_string(),
        );
        assert_eq!(r.as_str(), "");
    }

    #[test]
    fn parser_mode_is_full_parse() {
        assert!(matches!(
            PowerShellParser::get_parser_mode(),
            ParserMode::FullParse
        ));
    }

    #[test]
    fn process_impl_empty_returns_valid_json() {
        let out = process_impl("");
        t::assert_valid_json(&out, "process(empty)");
    }

    #[test]
    fn process_impl_whitespace_returns_valid_json() {
        let out = process_impl("   \n  ");
        t::assert_valid_json(&out, "process(whitespace)");
    }

    #[test]
    fn process_impl_parses_raw_powershell_source() {
        let out = process_impl(
            "function Greet {\n    param([string]$Name)\n    Write-Host \"Hello, $Name\"\n}\n\nfunction Add-Numbers($A, $B) {\n    return $A + $B\n}\n",
        );
        t::assert_valid_json(&out, "process(raw powershell)");
        let root: SemanticNode = serde_json::from_str(&out).unwrap();
        let labels = labels_for_type(&root, "function_statement");
        assert!(labels.contains(&"Greet".to_string()), "{labels:?}");
        assert!(labels.contains(&"Add-Numbers".to_string()), "{labels:?}");
        assert!(
            labels_for_type(&root, "command").contains(&"Write-Host".to_string()),
            "{root:?}"
        );
    }

    #[test]
    fn process_impl_handles_nested_script_blocks_without_recursion_failure() {
        let mut source = String::new();
        source.push_str("function Invoke-Outer {\n");
        source.push_str("    $items = 1..40\n");
        source.push_str("    $items | ForEach-Object {\n");
        for index in 0..40 {
            source.push_str(&format!(
                "        if ($_ -eq {index}) {{ Write-Host \"item {index}\" }}\n"
            ));
        }
        source.push_str("    }\n}\n");

        let out = process_impl(&source);
        t::assert_valid_json(&out, "process(nested powershell)");
        assert!(
            !out.contains("recursion") && !out.contains("fuel"),
            "unexpected recursion/fuel marker: {out}"
        );
        let root: SemanticNode = serde_json::from_str(&out).unwrap();
        assert!(
            labels_for_type(&root, "function_statement").contains(&"Invoke-Outer".to_string()),
            "{root:?}"
        );
    }

    #[test]
    fn process_impl_preserves_source_judged_utf8_and_crlf_spans() {
        // This test judges positions against the *source bytes*, independently
        // of another API returning the same possibly incorrect semantic tree.
        let source = "function Greet {\r\n    Write-Host 'café 🌍'\r\n}\r\n";
        let out = process_impl(source);
        t::assert_valid_json(&out, "process(utf8 crlf powershell)");
        let root: SemanticNode = serde_json::from_str(&out).unwrap();
        let lines: Vec<&str> = source.split('\n').collect();

        fn check(node: &SemanticNode, lines: &[&str]) {
            let p = &node.position;
            let (sl, el) = (p.start_line as usize, p.end_line as usize);
            assert!(sl <= el && el < lines.len(), "out-of-range lines: {node:?}");
            let start = lines[sl].strip_suffix('\r').unwrap_or(lines[sl]);
            let end = lines[el].strip_suffix('\r').unwrap_or(lines[el]);
            let (sc, ec) = (p.start_col as usize, p.end_col as usize);
            assert!(sc <= start.len() && start.is_char_boundary(sc), "invalid UTF-8 start: {node:?}");
            assert!(ec <= end.len() && end.is_char_boundary(ec), "invalid UTF-8 end: {node:?}");
            assert!(sl < el || sc <= ec, "reversed span: {node:?}");
            for child in &node.children {
                check(child, lines);
            }
        }

        fn find_first<'a>(node: &'a SemanticNode, kind: &str) -> Option<&'a SemanticNode> {
            if node.node_type == kind {
                return Some(node);
            }
            node.children.iter().find_map(|child| find_first(child, kind))
        }

        check(&root, &lines);

        let function = find_first(&root, "function_statement")
            .expect("the source contains a function declaration");
        assert_eq!(function.label, "Greet");
        assert_eq!(
            (function.position.start_line, function.position.start_col),
            (0, 0),
            "function must start at the first source byte"
        );
        assert_eq!(
            (function.position.end_line, function.position.end_col),
            (2, 1),
            "function must end immediately after its closing brace"
        );

        let literal = find_first(&root, "string_literal")
            .expect("the quoted Unicode string must survive semantic conversion");
        let quoted = "'café 🌍'";
        let line = lines[1].strip_suffix('\r').unwrap_or(lines[1]);
        let byte_start = line.find(quoted).expect("source contains the literal");
        assert_eq!(literal.position.start_line, 1);
        assert_eq!(literal.position.end_line, 1);
        assert_eq!(
            (literal.position.start_col as usize, literal.position.end_col as usize),
            (byte_start, byte_start + quoted.len()),
            "literal span must use UTF-8 bytes and exclude the CRLF delimiter"
        );
    }

    fn parse_tree(source: &str) -> SemanticNode {
        let out = process_impl(source);
        t::assert_valid_json(&out, "process(issue #8)");
        serde_json::from_str(&out).unwrap()
    }

    fn find_type<'a>(node: &'a SemanticNode, kind: &str) -> Option<&'a SemanticNode> {
        if node.node_type == kind {
            return Some(node);
        }
        node.children.iter().find_map(|child| find_type(child, kind))
    }

    /// (type, label) pairs in pre-order: the layout-free projection of a tree.
    fn projection(node: &SemanticNode, out: &mut Vec<(String, String)>) {
        out.push((node.node_type.clone(), node.label.clone()));
        for child in &node.children {
            projection(child, out);
        }
    }

    fn span(node: &SemanticNode) -> (u32, u32, u32, u32) {
        let p = &node.position;
        (p.start_line as u32, p.start_col as u32, p.end_line as u32, p.end_col as u32)
    }

    // Issue #8: `return 1` -> `return 2` collapsed to an empty array_literal_expression.
    #[test]
    fn return_integer_literal_keeps_value_and_span() {
        let old = parse_tree("function Answer { return 1 }\nAnswer\n");
        let new = parse_tree("function Answer { return 2 }\nAnswer\n");
        let (o, n) = (
            find_type(&old, "integer_literal").expect("old return literal"),
            find_type(&new, "integer_literal").expect("new return literal"),
        );
        assert_eq!((o.label.as_str(), n.label.as_str()), ("1", "2"));
        assert_eq!(span(o), (0, 25, 0, 26));
        assert_eq!(span(n), (0, 25, 0, 26));
        assert_ne!(o.structural_hash, n.structural_hash);
    }

    // Issue #8: `1 -lt 2` -> `1 -gt 2` exposed only the operand wrappers.
    #[test]
    fn comparison_operator_is_retained_with_span() {
        let old = parse_tree("Write-Output (1 -lt 2)\n");
        let new = parse_tree("Write-Output (1 -gt 2)\n");
        let (o, n) = (
            find_type(&old, "comparison_operator").expect("old operator"),
            find_type(&new, "comparison_operator").expect("new operator"),
        );
        assert_eq!((o.label.as_str(), n.label.as_str()), ("-lt", "-gt"));
        assert_eq!(span(o), (0, 16, 0, 19));
        assert_eq!(span(n), (0, 16, 0, 19));
        assert_eq!(labels_for_type(&old, "integer_literal"), vec!["1", "2"]);
    }

    #[test]
    fn real_literal_and_assignment_operator_are_retained() {
        let tree = parse_tree("$x += 1.5\n");
        assert_eq!(labels_for_type(&tree, "real_literal"), vec!["1.5"]);
        assert_eq!(labels_for_type(&tree, "assignement_operator"), vec!["+="]);
    }

    /// Two nested script blocks, as in every Pester test, were deeper than the host reads.
    #[test]
    fn nested_script_blocks_stay_far_from_the_depth_limit() {
        let mut source = "$x | Should -Be 3\n".to_string();
        for _ in 0..4 {
            source = format!("Describe \"d\" {{\n  foreach ($i in 1, 2) {{ if ($i -lt 3) {{\n{source}  }} }}\n}}\n");
        }
        let out = process_impl(&source);
        assert!(json_depth(&out) < MAX_OUTPUT_JSON_DEPTH, "depth {}", json_depth(&out));
        assert_eq!(labels_for_type(&parse_tree(&source), "command").len(), 5);
    }

    #[test]
    fn a_level_stays_when_it_has_a_token_of_its_own() {
        let list = |source: &str| {
            let mut out = Vec::new();
            projection(&parse_tree(source), &mut out);
            out
        };
        assert!(find_type(&parse_tree("$a = 1, 2\n"), "array_literal_expression").is_some());
        assert!(find_type(&parse_tree("$a = 1\n"), "array_literal_expression").is_none());
        assert_ne!(list("$a = ,1\n"), list("$a = 1\n"));
        assert_ne!(list("$a = -$b\n"), list("$a = $b\n"));
    }

    #[test]
    fn names_are_in_the_tree() {
        let tree = parse_tree(
            "class Shop : Base {\n  [int]$Size\n  [void] Open([int]$n) { return }\n}\n$s.Close(1)\nGet-Item file -Force\n",
        );
        assert_eq!(labels_for_type(&tree, "class_statement"), ["Shop"]);
        assert_eq!(labels_for_type(&tree, "class_property_definition"), ["$Size"]);
        let method = find_type(&tree, "method_statement").expect("method");
        assert_eq!((method.label.as_str(), method.parent_type.as_deref()), ("Open", Some("Shop")));
        assert_eq!(labels_for_type(&tree, "flow_control_statement"), ["return"]);
        assert!(labels_for_type(&tree, "simple_name").contains(&"Close".to_string()));
        assert_eq!(labels_for_type(&tree, "generic_token"), ["file"]);
        assert_eq!(labels_for_type(&tree, "command_parameter"), ["-Force"]);
    }

    // Controls: token-separating spacing stays layout-only; identity is byte-identical.
    #[test]
    fn spacing_and_identity_controls_project_identically() {
        let (mut a, mut b) = (Vec::new(), Vec::new());
        projection(&parse_tree("$x=1+2\nWrite-Output $x\n"), &mut a);
        projection(&parse_tree("$x = 1 + 2\nWrite-Output $x\n"), &mut b);
        assert_eq!(a, b);
        assert!(a.contains(&("integer_literal".to_string(), "2".to_string())), "{a:?}");
        let src = "Write-Output (1 -lt 2)\n";
        assert_eq!(process_impl(src), process_impl(src));
    }

    fn labels_for_type(node: &SemanticNode, node_type: &str) -> Vec<String> {
        let mut labels = Vec::new();
        push_labels_for_type(node, node_type, &mut labels);
        labels
    }

    fn push_labels_for_type(node: &SemanticNode, node_type: &str, labels: &mut Vec<String>) {
        if node.node_type == node_type {
            labels.push(node.label.clone());
        }
        for child in &node.children {
            push_labels_for_type(child, node_type, labels);
        }
    }
}

#[cfg(test)]
mod depth_limit_tests {
    use super::*;

    fn error_of(out: &str) -> Option<String> {
        let v: serde_json::Value = serde_json::from_str(out).expect("valid JSON");
        v.get("error").and_then(|e| e.as_str()).map(str::to_string)
    }

    #[test]
    fn deeply_nested_input_is_an_error_not_a_stack_overflow() {
        for input in ["[".repeat(5_000), "(".repeat(5_000), "{".repeat(5_000), "- ".repeat(5_000), "x\n".repeat(5_000)] {
            let out = process_impl(&input);
            serde_json::from_str::<serde_json::Value>(&out).expect("valid JSON");
        }
        for (open, close) in [("[", "]"), ("(", ")"), ("{", "}")] {
            let balanced = format!("{}{}", open.repeat(5_000), close.repeat(5_000));
            let out = process_impl(&balanced);
            assert!(json_depth(&out) <= MAX_OUTPUT_JSON_DEPTH, "{open}: depth {}", json_depth(&out));
            if let Some(message) = error_of(&out) {
                assert!(!message.is_empty());
            }
        }
    }

    #[test]
    fn output_the_host_cannot_read_is_an_error_envelope() {
        let input = format!("{}{}", "[{".repeat(128), "}]".repeat(128));
        let out = process_impl(&input);
        assert!(json_depth(&out) <= MAX_OUTPUT_JSON_DEPTH, "depth {}", json_depth(&out));
    }

    #[test]
    fn json_depth_skips_strings() {
        assert_eq!(json_depth(r#"{"a":["[[[{"]}"#), 2);
        assert_eq!(json_depth(r#"{"a":"\"[["}"#), 1);
    }
}
