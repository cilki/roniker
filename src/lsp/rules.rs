//! Holding a value to the [`Rule`]s declared on its field, the way garde does
//! once the application has loaded the document.

use super::diagnostics::{IntegerValue, codes, error, first_line_range};
use super::ts_utils;
use super::type_utils::{
    MAP_WRAPPERS, TRANSPARENT_WRAPPERS, array_element_type, extract_inner_type, is_wrapped_by,
    normalize_type, tuple_element_types, wrapped_type,
};
use crate::rust_analyzer::{Bound, FieldInfo, LengthMode, Rule, integer_bounds};
use std::collections::HashSet;
use tower_lsp_server::ls_types::Diagnostic;
use tree_sitter::Node;

/// A `rule-violation` for each of `field`'s rules that `node`, the value
/// written for it, breaks.
///
/// `node` is a value of the field's type: one that isn't never loads, so no
/// rule gets to see it, and here it breaks none.
pub fn rule_violations(node: &Node, content: &str, field: &FieldInfo) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();
    if !field.rules.is_empty() {
        // The name the document writes, which is not always the field's own: a
        // rule on what a newtype holds is broken by the field declared as it.
        let label = node
            .parent()
            .and_then(|parent| ts_utils::field_name(&parent, content))
            .unwrap_or("value");
        let declared = normalize_type(&field.type_name);
        check(
            node,
            content,
            label,
            &declared,
            &field.rules,
            &mut diagnostics,
        );
    }
    diagnostics
}

/// Remove the rule violations from `diagnostics`, found somewhere the
/// application doesn't check rules.
pub fn drop_rule_violations(diagnostics: &mut Vec<Diagnostic>) {
    diagnostics.retain(|diagnostic| !is_rule_violation(diagnostic));
}

pub fn is_rule_violation(diagnostic: &Diagnostic) -> bool {
    use tower_lsp_server::ls_types::NumberOrString;
    matches!(&diagnostic.code, Some(NumberOrString::String(code)) if code == codes::RULE_VIOLATION)
}

/// `rules` as a Markdown section for hover and completion documentation, or
/// nothing when there are none.
pub fn rules_markdown(rules: &[Rule]) -> String {
    if rules.is_empty() {
        return String::new();
    }
    let items: String = rules.iter().map(|rule| format!("\n- {rule}")).collect();
    format!("\n\n**Rules:**\n{items}")
}

fn check(
    node: &Node,
    content: &str,
    label: &str,
    declared: &str,
    rules: &[Rule],
    out: &mut Vec<Diagnostic>,
) {
    for rule in rules {
        if let Rule::Inner(rules) = rule {
            for (label, element, element_type) in inner_values(node, content, label, declared) {
                check(&element, content, &label, element_type, rules, out);
            }
        } else if let Some((value, declared)) = present_value(*node, content, declared)
            && let Some(got) = broken_by(rule, &value, content, declared)
        {
            out.push(error(
                first_line_range(&value, content),
                codes::RULE_VIOLATION,
                format!("{label}: {rule}, got {got}"),
            ));
        }
    }
}

/// The value written in `node` and its type, seen through any `Option` and any
/// wrapper a document doesn't write. `None` for an `Option`'s `None`, which
/// breaks no rule.
fn present_value<'t, 'd>(
    mut node: Node<'t>,
    content: &str,
    mut declared: &'d str,
) -> Option<(Node<'t>, &'d str)> {
    loop {
        if let Some(inner) = extract_inner_type(declared, "Option<") {
            node = option_value(node, content)?;
            declared = inner;
        } else if let Some(inner) = wrapped_type(declared, &TRANSPARENT_WRAPPERS) {
            declared = inner;
        } else {
            return Some((node, declared));
        }
    }
}

/// What `node`, written for an `Option`, holds: the value in a `Some(..)`, or
/// the bare value `implicit_some` allows. `None` for a `None`, and for a
/// `Some(..)` around anything but one value, which holds a struct's fields or
/// a tuple's positions with no node of their own.
fn option_value<'t>(node: Node<'t>, content: &str) -> Option<Node<'t>> {
    if ts_utils::is_some(&node, content) {
        return ts_utils::unwrap_some(&node, content);
    }
    (ts_utils::node_text(&node, content) != Some("None")).then_some(node)
}

/// The values garde's `inner` applies its rules to, each with its label and
/// type: the elements of a `Vec`, a slice or a fixed-size array, or the value
/// an `Option` holds.
fn inner_values<'t, 'd>(
    node: &Node<'t>,
    content: &str,
    label: &str,
    mut declared: &'d str,
) -> Vec<(String, Node<'t>, &'d str)> {
    while let Some(inner) = wrapped_type(declared, &TRANSPARENT_WRAPPERS) {
        declared = inner;
    }
    if let Some(inner) = extract_inner_type(declared, "Option<") {
        return option_value(*node, content)
            .map(|value| (label.to_string(), value, inner))
            .into_iter()
            .collect();
    }
    let (elements, element_type) = if let Some(element) = array_element_type(declared) {
        (ts_utils::array_elements(node, content), element)
    } else if declared.starts_with('[')
        && let Some(element) = tuple_element_types(declared).and_then(|t| t.first().copied())
    {
        (ts_utils::tuple_elements(node, content), element)
    } else {
        return Vec::new();
    };
    elements
        .into_iter()
        .enumerate()
        .map(|(i, element)| (format!("{label}[{i}]"), element, element_type))
        .collect()
}

/// What `node`, a value of the type `declared`, has in place of what `rule`
/// asks for, or `None` when it satisfies it or the server can't tell.
///
/// Only the types garde itself implements a rule for are checked. A type of
/// the consumer's own can implement one too, by code the analyzer can't see
/// into.
fn broken_by(rule: &Rule, node: &Node, content: &str, declared: &str) -> Option<String> {
    let text = ts_utils::node_text(node, content)?;
    let string = || {
        matches!(declared, "String" | "str" | "&str")
            .then(|| crate::ron_options().from_str::<String>(text).ok())
            .flatten()
    };
    let broken = match rule {
        Rule::Range { min, max } => {
            let (min, max) = (literal(min), literal(max));
            match declared {
                "f32" => out_of_float_range::<f32>(text, min, max)?,
                "f64" => out_of_float_range::<f64>(text, min, max)?,
                _ => {
                    integer_bounds(declared)?;
                    let ron::Value::Number(number) = crate::ron_options().from_str(text).ok()?
                    else {
                        return None;
                    };
                    let value = IntegerValue::of(&number)?;
                    outside(
                        value,
                        min.and_then(IntegerValue::parse),
                        max.and_then(IntegerValue::parse),
                    )
                }
            }
        }
        Rule::Length { mode, min, max } => {
            let length = match string() {
                Some(string) => match mode {
                    LengthMode::Simple | LengthMode::Bytes => string.len(),
                    LengthMode::Chars => string.chars().count(),
                    LengthMode::Utf16 => string.encode_utf16().count(),
                    LengthMode::Graphemes => return None,
                },
                None => collection_length(node, content, declared)?,
            };
            let parse = |bound: Option<&str>| bound.and_then(|b| b.parse::<usize>().ok());
            return outside(length, parse(literal(min)), parse(literal(max)))
                .then(|| length.to_string());
        }
        Rule::Ascii => !string()?.is_ascii(),
        Rule::Alphanumeric => !string()?.chars().all(char::is_alphanumeric),
        Rule::Prefix(prefix) => !string()?.starts_with(prefix.as_str()),
        Rule::Suffix(suffix) => !string()?.ends_with(suffix.as_str()),
        Rule::Contains(part) => !string()?.contains(part.as_str()),
        Rule::Inner(_) | Rule::Unchecked(_) => false,
    };
    broken.then(|| text.to_string())
}

fn literal(bound: &Option<Bound>) -> Option<&str> {
    match bound {
        Some(Bound::Literal(text)) => Some(text),
        Some(Bound::Expression(_)) | None => None,
    }
}

fn outside<T: PartialOrd>(value: T, min: Option<T>, max: Option<T>) -> bool {
    min.is_some_and(|min| value < min) || max.is_some_and(|max| value > max)
}

/// Whether the number `text` is outside `min` and `max`, all three read as the
/// field's own type: an `f32` field's `0.1` is not below a `min` of `0.1`.
fn out_of_float_range<T>(text: &str, min: Option<&str>, max: Option<&str>) -> Option<bool>
where
    T: PartialOrd + std::str::FromStr + serde::de::DeserializeOwned,
{
    let value: T = crate::ron_options().from_str(text).ok()?;
    let parse = |bound: Option<&str>| bound.and_then(|b| b.parse::<T>().ok());
    Some(outside(value, parse(min), parse(max)))
}

/// How many elements or entries the collection `node` holds once loaded, or
/// `None` when `declared` is no collection or `node` isn't written as one.
fn collection_length(node: &Node, content: &str, declared: &str) -> Option<usize> {
    let distinct = |nodes: Vec<Node>| {
        let texts: HashSet<_> = nodes
            .iter()
            .map(|node| ts_utils::node_text(node, content))
            .collect();
        texts.len()
    };
    if array_element_type(declared).is_some() && ts_utils::value_kind(node, content) == "array" {
        let elements = ts_utils::array_elements(node, content);
        // A set keeps one of each element.
        return Some(match is_wrapped_by(declared, &["HashSet<", "BTreeSet<"]) {
            true => distinct(elements),
            false => elements.len(),
        });
    }
    if is_wrapped_by(declared, &MAP_WRAPPERS) && node.kind() == "map" {
        // A key written twice is one entry.
        let entries = ts_utils::map_entries(node);
        return Some(distinct(entries.into_iter().map(|(key, _)| key).collect()));
    }
    None
}

#[cfg(all(test, feature = "analyze"))]
mod tests {
    use super::super::diagnostics::validate_ron_with_analyzer;
    use crate::rust_analyzer::{Bound, FieldInfo, LengthMode, Rule, RustAnalyzer};
    use tower_lsp_server::ls_types::DiagnosticSeverity;

    fn analyze(source: &str) -> RustAnalyzer {
        let mut analyzer = RustAnalyzer::with_root_type("crate::Config");
        analyzer.add_source_with_prefix("crate", source).unwrap();
        analyzer
    }

    /// The code and message of every error in `content`.
    fn errors(analyzer: &RustAnalyzer, content: &str) -> Vec<String> {
        let root = analyzer.root_type_info().unwrap();
        validate_ron_with_analyzer(content, None, root, analyzer)
            .into_iter()
            .filter(|d| d.severity == Some(DiagnosticSeverity::ERROR))
            .map(|d| {
                let Some(tower_lsp_server::ls_types::NumberOrString::String(code)) = d.code else {
                    panic!("an error without a code: {}", d.message);
                };
                format!("{code}: {}", d.message)
            })
            .collect()
    }

    /// Each case is a field's attribute and type, values that satisfy it, and
    /// values that don't with what is reported. All were run through garde
    /// 0.23 itself, which accepts and refuses the same ones.
    #[test]
    fn holds_a_value_to_its_rules() {
        type Case<'a> = (&'a str, &'a str, &'a [&'a str], &'a [(&'a str, &'a str)]);
        let cases: &[Case] = &[
            (
                "range(min = 1_024)",
                "u16",
                &["1024", "0x400", "65535"],
                &[
                    ("80", "f: must be at least 1024, got 80"),
                    ("0x10", "f: must be at least 1024, got 0x10"),
                ],
            ),
            (
                "range(min = -5, max = 5i8)",
                "i8",
                &["-5", "0", "5"],
                &[
                    ("-6", "f: must be between -5 and 5, got -6"),
                    ("6", "f: must be between -5 and 5, got 6"),
                ],
            ),
            (
                "range(max = 170141183460469231731687303715884105728)",
                "u128",
                &["170141183460469231731687303715884105728", "1"],
                &[(
                    "170141183460469231731687303715884105729",
                    "f: must be at most 170141183460469231731687303715884105728, \
                     got 170141183460469231731687303715884105729",
                )],
            ),
            (
                "range(min = 0.1, max = 1.0)",
                "f32",
                &["0.1", "1"],
                &[("0.05", "f: must be between 0.1 and 1.0, got 0.05")],
            ),
            (
                "range(equal = 7)",
                "Option<u8>",
                &["None", "7", "Some(7)"],
                &[
                    ("6", "f: must be exactly 7, got 6"),
                    ("Some(8)", "f: must be exactly 7, got 8"),
                ],
            ),
            (
                "length(min = 1, max = 4)",
                "String",
                &["\"a\"", "\"\\n\\n\\n\\n\"", "r#\"abcd\"#"],
                &[
                    ("\"\"", "f: must have a length of between 1 and 4, got 0"),
                    // Bytes, not characters.
                    ("\"ééé\"", "f: must have a length of between 1 and 4, got 6"),
                ],
            ),
            (
                "length(chars, max = 2)",
                "String",
                &["\"éé\""],
                &[(
                    "\"ééé\"",
                    "f: must have a length in characters of at most 2, got 3",
                )],
            ),
            (
                "length(utf16, max = 1)",
                "String",
                &["\"é\""],
                &[(
                    "\"\u{1F600}\"",
                    "f: must have a length in UTF-16 code units of at most 1, got 2",
                )],
            ),
            (
                "length(min = 2)",
                "Vec<u8>",
                &["[1, 1]", "[1, /* 2 */ 3,]"],
                &[("[1]", "f: must have a length of at least 2, got 1")],
            ),
            (
                "length(equal = 1)",
                "std::collections::HashSet<u8>",
                &["[1]", "[1, 1]"],
                &[("[1, 2]", "f: must have a length of exactly 1, got 2")],
            ),
            (
                "length(max = 1)",
                "std::collections::BTreeMap<String, u8>",
                &["{}", "{\"a\": 1, \"a\": 2}"],
                &[(
                    "{\"a\": 1, \"b\": 1}",
                    "f: must have a length of at most 1, got 2",
                )],
            ),
            (
                "ascii",
                "String",
                &["\"a b\""],
                &[("\"é\"", "f: must be ASCII, got \"é\"")],
            ),
            (
                "alphanumeric",
                "Option<String>",
                &["\"é1\"", "None"],
                &[("\"a b\"", "f: must be alphanumeric, got \"a b\"")],
            ),
            (
                "prefix(\"/\"), suffix(\"g\"), contains(\"lo\")",
                "String",
                &["\"/log\""],
                &[("\"/lag\"", "f: must contain \"lo\", got \"/lag\"")],
            ),
            (
                "length(min = 1), inner(range(min = 10))",
                "Vec<u8>",
                &["[10, 11]"],
                &[
                    ("[10, 9]", "f[1]: must be at least 10, got 9"),
                    ("[]", "f: must have a length of at least 1, got 0"),
                ],
            ),
            (
                "inner(ascii)",
                "[String; 2]",
                &["(\"a\", \"b\")"],
                &[("(\"a\", \"é\")", "f[1]: must be ASCII, got \"é\"")],
            ),
            (
                "inner(inner(length(min = 1)))",
                "Option<Vec<String>>",
                &["None", "[]", "Some([\"a\"])"],
                &[(
                    "Some([\"\"])",
                    "f[0]: must have a length of at least 1, got 0",
                )],
            ),
        ];
        for (rules, ty, satisfying, breaking) in cases {
            let analyzer = analyze(&format!(
                "#[derive(Deserialize, garde::Validate)]\n\
                 pub struct Config {{ #[garde({rules})] pub f: {ty} }}"
            ));
            for value in *satisfying {
                let found = errors(&analyzer, &format!("(f: {value})"));
                assert_eq!(found, Vec::<String>::new(), "{rules} on {ty}: {value}");
            }
            for (value, message) in *breaking {
                let found = errors(&analyzer, &format!("(f: {value})"));
                assert_eq!(found, [format!("rule-violation: {message}")]);
            }
        }
    }

    /// A rule the analyzer can't evaluate reports nothing, whatever is written,
    /// and doesn't stop the ones beside it from being checked.
    #[test]
    fn leaves_what_it_cannot_evaluate_alone() {
        let analyzer = analyze(
            r#"
            pub struct Config {
                #[garde(range(min = MIN_PORT, max = 9000))]
                pub port: u16,
                #[garde(custom(is_name), if(cond = self.port > 1, length(min = 9)), matches(port))]
                pub name: String,
                #[garde(adapt(reversed), prefix("a"))]
                pub adapted: String,
                #[garde(length(min = 5))]
                #[serde(with = "hex")]
                pub key: Vec<u8>,
                #[garde(length(graphemes, min = 5))]
                pub label: String,
                #[garde(length(min = 5))]
                pub secret: Secret<String>,
            }
            "#,
        );
        let document = |port: &str| {
            format!(
                "(port: {port}, name: \"\", adapted: \"b\", key: \"ff\", label: \"\", \
                 secret: Plaintext(\"\"))"
            )
        };
        assert_eq!(errors(&analyzer, &document("1")), Vec::<String>::new());
        assert_eq!(
            errors(&analyzer, &document("9001")),
            ["rule-violation: port: must be between MIN_PORT and 9000, got 9001"]
        );
    }

    /// A value that doesn't load is reported for that alone.
    #[test]
    fn reports_no_rule_on_a_value_of_the_wrong_type() {
        let analyzer =
            analyze("pub struct Config { #[garde(range(max = 10), custom(f))] pub f: u8 }");
        assert_eq!(
            errors(&analyzer, "(f: 300)"),
            ["type-mismatch: Type mismatch: 300 is out of range for u8"]
        );
    }

    /// garde descends into a field's own type only under `dive`, and never
    /// into a map's keys, so what a rule says there is never enforced. A
    /// container that doesn't use garde says nothing either way.
    #[test]
    fn follows_dive_into_nested_types() {
        let nested = r#"
            #[derive(PartialEq, Eq, Hash)]
            pub struct Port(#[garde(range(min = 10))] pub u16);
            pub struct Server { #[garde(dive)] #[serde(rename = "p")] pub port: Port }
            pub enum Mode {
                Run(#[garde(dive)] Server),
                Skip(#[garde(skip)] Server),
                At(#[garde(range(min = 10))] u16),
                On { #[garde(range(min = 10))] port: u16 },
            }
        "#;
        let below = |label: &str| format!("rule-violation: {label}: must be at least 10, got 1");
        let cases = [
            ("#[garde(dive)]", "Server", "(p: 1)", Some("p")),
            ("#[garde(skip)]", "Server", "(p: 1)", None),
            ("", "Server", "(p: 1)", Some("p")),
            ("#[garde(length(min = 1))]", "Vec<Server>", "[(p: 1)]", None),
            (
                "#[garde(length(min = 1), dive)]",
                "Vec<Server>",
                "[(p: 1)]",
                Some("p"),
            ),
            ("#[garde(dive)]", "Port", "1", Some("f")),
            (
                "#[garde(dive)]",
                "HashMap<Port, Port>",
                "{1: 1}",
                Some("value"),
            ),
            ("#[garde(dive)]", "HashMap<Port, Port>", "{1: 10}", None),
            ("#[garde(dive)]", "Option<Server>", "Some(p: 1)", Some("p")),
            ("#[garde(skip)]", "Option<Server>", "Some(p: 1)", None),
            ("#[garde(dive)]", "Mode", "Run(p: 1)", Some("p")),
            ("#[garde(dive)]", "Mode", "Skip(p: 1)", None),
            ("#[garde(dive)]", "Mode", "At(1)", Some("value")),
            ("#[garde(dive)]", "Mode", "On(port: 1)", Some("port")),
            ("#[garde(dive)] #[serde(flatten)]", "Server", "", Some("p")),
            ("#[garde(skip)] #[serde(flatten)]", "Server", "", None),
        ];
        for (attributes, ty, value, label) in cases {
            let analyzer = analyze(&format!(
                "pub struct Config {{ {attributes} pub f: {ty} }} {nested}"
            ));
            let document = match value {
                "" => "(p: 1)".to_string(),
                value => format!("(f: {value})"),
            };
            let expected: Vec<String> = label.map(below).into_iter().collect();
            assert_eq!(
                errors(&analyzer, &document),
                expected,
                "{attributes} {ty}: {value}"
            );
        }

        let analyzer = analyze(&format!(
            "#[garde(allow_unvalidated)] pub struct Config {{ pub f: Server }} {nested}"
        ));
        assert_eq!(errors(&analyzer, "(f: (p: 1))"), Vec::<String>::new());
    }

    #[test]
    fn reads_garde_attributes() {
        let analyzer = analyze(
            r#"
            pub struct Config {
                #[garde(length(bytes, min = 1, max = MAX + 1), rename("x"), code("y"))]
                #[garde(inner(ascii, custom(|v, _| check(v))))]
                pub f: Vec<String>,
            }
            "#,
        );
        let config = analyzer.root_type_info().unwrap();
        let rules = &config.find_field("f").unwrap().rules;
        assert_eq!(
            *rules,
            [
                Rule::Length {
                    mode: LengthMode::Bytes,
                    min: Some(Bound::Literal("1".to_string())),
                    max: Some(Bound::Expression("MAX + 1".to_string())),
                },
                Rule::Inner(vec![
                    Rule::Ascii,
                    Rule::Unchecked("custom(|v, _| check(v))".to_string()),
                ]),
            ]
        );
        assert_eq!(
            super::rules_markdown(rules),
            "\n\n**Rules:**\n\
             \n- must have a length in bytes of between 1 and MAX + 1\
             \n- each value inside must be ASCII; each value inside must satisfy \
             `custom(|v, _| check(v))` (checked by the application)"
        );
        assert_eq!(super::rules_markdown(&[]), "");

        // They reach the application the way the rest of the analyzer does,
        // and an analyzer serialized before there were rules still loads.
        let json = serde_json::to_string(config.find_field("f").unwrap()).unwrap();
        let read: FieldInfo = serde_json::from_str(&json).unwrap();
        assert_eq!(read.rules, *rules);
        let old = r#"{"name":"f","type_name":"u8","docs":null,"line":null,"column":null,"has_default":false}"#;
        assert!(
            serde_json::from_str::<FieldInfo>(old)
                .unwrap()
                .rules
                .is_empty()
        );
    }
}
