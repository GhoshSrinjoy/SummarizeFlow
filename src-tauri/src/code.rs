//! Reads code as a syntax tree, the way an editor does. Long code can then be shortened without losing its
//! outline, and cut between functions rather than in the middle of one.

use std::collections::{BTreeSet, HashSet};
use std::ops::Range;
use tree_sitter::{Language, Node, Parser, Tree};

/// A function with a body of up to this many lines is shown whole. Inside another function it is half that.
const SHORT: usize = 12;
/// About how many lines to keep of a longer one.
const KEEP: usize = 16;
/// Tables and texts written into the code are cut after this many lines.
const LITERAL: usize = 16;

fn language(rel: &str) -> Option<Language> {
    Some(match rel.rsplit('.').next()?.to_lowercase().as_str() {
        "py" | "pyi" => tree_sitter_python::LANGUAGE.into(),
        "js" | "jsx" | "mjs" | "cjs" => tree_sitter_javascript::LANGUAGE.into(),
        "ts" | "mts" | "cts" => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
        "tsx" => tree_sitter_typescript::LANGUAGE_TSX.into(),
        "rs" => tree_sitter_rust::LANGUAGE.into(),
        "go" => tree_sitter_go::LANGUAGE.into(),
        "java" => tree_sitter_java::LANGUAGE.into(),
        "kt" | "kts" => tree_sitter_kotlin_ng::LANGUAGE.into(),
        "scala" => tree_sitter_scala::LANGUAGE.into(),
        "c" => tree_sitter_c::LANGUAGE.into(),
        "h" | "cc" | "cpp" | "cxx" | "hpp" | "hh" | "hxx" | "ino" | "cu" | "cuh" => tree_sitter_cpp::LANGUAGE.into(),
        _ => return None,
    })
}

/// `None` if the language isn't known, or if the text isn't really written in it.
fn parse(rel: &str, text: &str) -> Option<Tree> {
    let mut parser = Parser::new();
    parser.set_language(&language(rel)?).ok()?;
    let tree = parser.parse(text, None)?;
    // One macro can make a stretch of C++ unreadable. The functions found in it are still functions.
    let size = |nodes: Vec<Node>| nodes.iter().map(|n| n.byte_range().len()).sum::<usize>();
    let errors = children(tree.root_node()).into_iter().filter(|n| n.is_error());
    let broken: usize = errors.map(|e| e.byte_range().len() - size(children(e).into_iter().filter(|n| function_body(*n).is_some()).collect())).sum();
    (broken * 5 <= text.len() * 2).then_some(tree)
}

fn children(node: Node) -> Vec<Node> {
    node.named_children(&mut node.walk()).collect()
}

fn lines(node: Node) -> usize {
    node.end_position().row - node.start_position().row + 1
}

fn is_comment(node: Node) -> bool {
    node.kind().contains("comment")
}

/// A text that stands on its own, which is how Python documents things.
fn is_docstring(node: Node) -> bool {
    node.kind() == "expression_statement" && matches!(children(node)[..], [only] if only.kind() == "string")
}

/// The body of a function, method, constructor or lambda.
fn function_body(node: Node) -> Option<Node> {
    let kind = node.kind();
    if !["function", "method", "constructor", "closure", "lambda", "func_literal"].iter().any(|k| kind.contains(k)) {
        return None;
    }
    let body = node.child_by_field_name("body").or_else(|| children(node).into_iter().find(|c| c.kind() == "function_body"))?;
    // Kotlin wraps the block once more.
    match children(body)[..] {
        [inner] if body.kind() == "function_body" && inner.kind() == "block" => Some(inner),
        _ => Some(body),
    }
}

/// What holds functions and types: a class, an `impl`, a namespace.
fn members(node: Node) -> Option<Node> {
    let kind = node.kind();
    if !["class", "impl", "trait", "interface", "mod_item", "module", "namespace", "object", "linkage"].iter().any(|k| kind.contains(k)) {
        return None;
    }
    let bodies = ["class_body", "enum_class_body", "template_body"];
    node.child_by_field_name("body").or_else(|| children(node).into_iter().find(|c| bodies.contains(&c.kind())))
}

/// Whatever a statement wraps: `export class A {}` is about the class.
fn unwrap(node: Node) -> Node {
    if !["export_statement", "decorated_definition", "template_declaration"].contains(&node.kind()) {
        return node;
    }
    let inner = ["declaration", "definition"].iter().find_map(|f| node.child_by_field_name(f));
    inner.or_else(|| children(node).pop()).unwrap_or(node)
}

/// Cuts the text into its functions, types and other statements, each with the comments above it. Together
/// they are the whole text. A class longer than `most` bytes is cut into its members.
pub fn items(rel: &str, text: &str, most: usize) -> Option<Vec<Range<usize>>> {
    fn visit(node: Node, most: usize, starts: &mut Vec<usize>) {
        let mut attached = false;
        for child in children(node) {
            if !attached {
                starts.push(child.start_byte());
            }
            // A comment or an attribute belongs to what follows it.
            attached = is_comment(child) || child.kind() == "attribute_item" || child.kind() == "decorator";
            if child.byte_range().len() > most {
                if let Some(body) = if child.is_error() { Some(child) } else { members(unwrap(child)) } {
                    visit(body, most, starts);
                }
            }
        }
    }
    let tree = parse(rel, text)?;
    let mut starts = vec![];
    visit(tree.root_node(), most, &mut starts);
    // Begin at the start of the line, so that the indentation comes along.
    let mut cuts: BTreeSet<usize> = starts.into_iter().map(|at| line_start(text, at)).collect();
    cuts.extend([0, text.len()]);
    let cuts: Vec<usize> = cuts.into_iter().collect();
    Some(cuts.windows(2).map(|w| w[0]..w[1]).collect())
}

/// The same code with long functions cut down. Every name, signature and comment outside of them stays, and
/// a comment says how many lines were left out and which of the project's functions they call. The parts in
/// `whole` stay as they are.
pub fn shorten(rel: &str, text: &str, whole: &[Range<usize>]) -> Option<String> {
    let tree = parse(rel, text)?;
    let root = tree.root_node();
    let python = rel.ends_with(".py") || rel.ends_with(".pyi");
    let mut known = HashSet::new();
    names(root, text, &mut known);
    let mut short = Short { text, python, known, whole, out: String::with_capacity(text.len()), at: 0 };

    // The same licence at the top of every file says nothing about this one.
    let mut end = 0;
    for comment in children(root).into_iter().take_while(|n| is_comment(*n)) {
        if end > 0 && text[end..comment.start_byte()].matches('\n').count() > 1 {
            break;
        }
        end = comment.end_byte();
    }
    let top = text[..end].to_lowercase();
    if top.contains("copyright") || top.contains("licensed under") {
        short.at = end;
    }
    short.visit(root, is_test(rel));
    short.copy(text.len());

    // Two blank lines say no more than one.
    let mut out = String::with_capacity(short.out.len());
    let mut blank = true;
    for line in short.out.lines().map(str::trim_end) {
        if !(line.is_empty() && blank) {
            out.push_str(line);
            out.push('\n');
        }
        blank = line.is_empty();
    }
    (out.len() < text.len()).then_some(out)
}

/// The names of the functions, types and constants a file defines, in the order they come.
pub fn defined(rel: &str, text: &str) -> Vec<String> {
    fn visit(node: Node, text: &str, out: &mut Vec<String>) {
        for child in children(node) {
            let kind = child.kind();
            let defines = ["function", "method", "class", "struct", "enum", "trait", "interface", "type", "const", "object", "declarator", "static"];
            // `Mutex<App>` has a name as well, but it is somebody else's.
            let defines = kind != "generic_type" && defines.iter().any(|k| kind.contains(k));
            if let Some(name) = name(child).filter(|_| defines).map(|n| &text[n.byte_range()]) {
                if name.len() > 2 && !name.contains(char::is_whitespace) && !out.iter().any(|o| o == name) {
                    out.push(name.to_string());
                }
            }
            if function_body(child).is_none() {
                visit(child, text, out);
            }
        }
    }
    let mut out = vec![];
    if let Some(tree) = parse(rel, text) {
        visit(tree.root_node(), text, &mut out);
    }
    out
}

/// The name a definition gives. In C it is at the end of a chain of declarators.
fn name(node: Node) -> Option<Node> {
    let mut at = node.child_by_field_name("name").or_else(|| node.child_by_field_name("declarator"))?;
    while let Some(inner) = at.child_by_field_name("declarator") {
        at = inner;
    }
    Some(at)
}

fn is_test(rel: &str) -> bool {
    let rel = rel.to_lowercase();
    let mut path = rel.rsplit('/');
    let name = path.next().unwrap_or("");
    let stem = name.split_once('.').map_or(name, |(s, _)| s);
    [".test.", ".spec."].iter().any(|k| name.contains(k)) || stem.starts_with("test_") || stem.ends_with("_test") || path.any(|d| ["test", "tests", "__tests__"].contains(&d))
}

/// The functions this file defines and the names it imports.
fn names<'a>(node: Node, text: &'a str, out: &mut HashSet<&'a str>) {
    let kind = node.kind();
    if kind.contains("import") || kind == "use_declaration" {
        out.extend(text[node.byte_range()].split(|c: char| !(c.is_alphanumeric() || c == '_')).filter(|w| w.len() > 3));
        return;
    }
    if function_body(node).is_some() {
        out.extend(name(node).map(|n| &text[n.byte_range()]));
    }
    children(node).into_iter().for_each(|c| names(c, text, out));
}

fn line_start(text: &str, at: usize) -> usize {
    text[..at].rfind('\n').map_or(0, |n| n + 1)
}

fn line_end(text: &str, at: usize) -> usize {
    text[at..].find('\n').map_or(text.len(), |n| at + n)
}

struct Short<'a> {
    text: &'a str,
    python: bool,
    known: HashSet<&'a str>,
    whole: &'a [Range<usize>],
    out: String,
    /// How far into `text` the output has got.
    at: usize,
}

impl Short<'_> {
    /// Looks for functions and long literals. Everything else stays as it is.
    fn visit(&mut self, node: Node, test: bool) {
        for child in children(node) {
            let whole = self.whole.iter().any(|w| w.start <= child.start_byte() && child.end_byte() <= w.end);
            if whole || child.start_byte() < self.at || lines(child) == 1 || is_docstring(child) {
                continue;
            }
            if let Some(body) = function_body(child) {
                if test && lines(body) > 2 {
                    // The name of a test says what it checks.
                    let bracket = body.end_byte() - self.closing(body);
                    self.copy(if bracket > 0 { body.start_byte() + 1 } else { self.text[..body.start_byte()].trim_end().len() });
                    self.leave_out(self.closing(body), None);
                } else if lines(body) > SHORT {
                    self.function(body, 1);
                }
                continue;
            }
            // The main part of a script. If the parser lost its way, it may take anything for that.
            let script = node.parent().is_none() && !node.has_error();
            let block = script && ["if_statement", "with_statement", "try_statement", "for_statement", "while_statement"].contains(&child.kind());
            if let Some(body) = child.child_by_field_name("body").or(child.child_by_field_name("consequence")).filter(|b| block && lines(*b) > SHORT) {
                self.function(body, 1);
                continue;
            }
            let kind = child.kind().trim_end_matches("_expression").trim_end_matches("_literal").trim_end_matches("_initializer");
            let literal = ["array", "list", "initializer_list", "dictionary", "object", "tuple", "set", "string", "raw_string", "template_string", "multiline_string"];
            if literal.contains(&kind) && lines(child) > LITERAL + 4 && child.child_by_field_name("body").is_none() {
                let mut at = child.start_byte();
                for _ in 0..LITERAL {
                    at = line_end(self.text, at) + 1;
                }
                self.copy(at);
                self.leave_out(line_start(self.text, child.end_byte()), None);
                self.out.push('\n');
                continue;
            }
            let name = child.child_by_field_name("name").map_or("", |n| &self.text[n.byte_range()]);
            self.visit(child, test || (child.kind() == "mod_item" && name.starts_with("test")));
        }
    }

    /// Keeps what each statement begins with, and what the function ends with.
    fn function(&mut self, body: Node, level: usize) {
        // Go keeps the statements of a block in a list of their own.
        let statements: Vec<Node> = children(body).into_iter().flat_map(|n| if n.kind() == "statement_list" { children(n) } else { vec![n] }).collect();
        let end = self.closing(body);
        // Past the opening bracket.
        self.copy(body.start_byte() + body.end_byte() - end);
        let mut kept = 0;
        for (n, &statement) in statements.iter().enumerate() {
            let last = n + 1 == statements.len();
            let start = line_start(self.text, statement.start_byte()).max(body.start_byte());
            if statement.start_byte() < self.at || (kept >= KEEP / level && !last && self.inner(statement).is_none()) {
                continue;
            }
            // Anything passed over until now, except the comments that belong to this one.
            let above = statements[..n].iter().rev().take_while(|s| is_comment(**s)).last().map_or(start, |s| line_start(self.text, s.start_byte()));
            self.gap(above.max(self.at), body);
            self.copy(start);
            if let Some(inner) = self.inner(statement) {
                self.copy(inner.start_byte());
                if lines(inner) > SHORT / (level + 1) {
                    self.function(inner, level + 1);
                }
                self.copy(statement.end_byte());
                kept += 1;
            } else if lines(statement) <= 3 || is_comment(statement) || (is_docstring(statement) && lines(statement) <= LITERAL) {
                self.copy(statement.end_byte());
                kept += if is_comment(statement) || is_docstring(statement) { 0 } else { lines(statement) };
            } else {
                self.copy(line_end(self.text, statement.start_byte()));
                let last_line = line_start(self.text, statement.end_byte());
                let tail = last_line + self.text[last_line..].len() - self.text[last_line..].trim_start().len();
                // Python ends a block without a bracket.
                let bracket = self.text[tail..].starts_with([')', ']', '}', '"', '\'']);
                self.leave_out(if self.python && !bracket { statement.end_byte() } else { tail }, Some(statement));
                self.copy(statement.end_byte());
                kept += 1;
            }
        }
        self.gap(end, body);
    }

    /// The body of a function that begins on the first line of this statement, as in `const send = () => {`.
    fn inner<'t>(&self, statement: Node<'t>) -> Option<Node<'t>> {
        fn find<'t>(node: Node<'t>, row: usize) -> Option<Node<'t>> {
            if node.start_position().row > row || lines(node) <= 3 {
                return None;
            }
            function_body(node).filter(|b| b.start_position().row <= row + 8 && lines(*b) > 3).or_else(|| children(node).into_iter().find_map(|c| find(c, row)))
        }
        find(statement, statement.start_position().row)
    }

    /// Where the body's closing bracket is, or its end if it has none.
    fn closing(&self, body: Node) -> usize {
        let text = &self.text[body.byte_range()];
        body.end_byte() - usize::from(text.starts_with('{') && text.ends_with('}'))
    }

    /// Copies everything up to `to`.
    fn copy(&mut self, to: usize) {
        if to > self.at {
            self.out.push_str(&self.text[self.at..to]);
            self.at = to;
        }
    }

    /// Leaves out whole lines up to `to`, with a note on a line of its own.
    fn gap(&mut self, to: usize, within: Node) {
        let from = self.at.min(to);
        let left_out = &self.text[from..to];
        // The note would be as long as what it replaces.
        if left_out.trim().len() < 80 {
            return self.copy(to);
        }
        let first = from + left_out.len() - left_out.trim_start().len();
        self.copy(first);
        let last = to - (left_out.len() - left_out.trim_end().len());
        self.leave_out(last, Some(within));
        self.copy(to);
    }

    /// Replaces everything up to `to` with a note. Functions called in it are looked up `within` this node.
    fn leave_out(&mut self, to: usize, within: Option<Node>) {
        let from = self.at.min(to);
        let count = self.text[from..to].lines().filter(|l| !l.trim().is_empty()).count();
        if count == 0 {
            return;
        }
        let mut calls = vec![];
        if let Some(node) = within {
            self.calls(node, &(from..to), &mut calls);
        }
        let calls = if calls.is_empty() { String::new() } else { format!(", calling {}", calls.join(", ")) };
        let lines = if count == 1 { "line" } else { "lines" };
        let own_line = self.out.trim_end_matches([' ', '\t']).ends_with('\n');
        self.out.push_str(&match (self.python, own_line) {
            (true, true) => format!("# … {count} {lines}{calls}"),
            (true, false) if self.out.ends_with(':') => format!(" ...  # {count} {lines}{calls}"),
            (true, false) => format!("  # … {count} {lines}{calls}\n"),
            (false, true) => format!("/* … {count} {lines}{calls} */"),
            (false, false) => format!(" /* … {count} {lines}{calls} */ "),
        });
        self.at = to;
    }

    fn calls(&self, node: Node, part: &Range<usize>, out: &mut Vec<String>) {
        const MOST: usize = 6;
        if out.len() >= MOST || node.end_byte() <= part.start || node.start_byte() >= part.end {
            return;
        }
        if ["call", "call_expression", "method_invocation"].contains(&node.kind()) {
            let name = node.child_by_field_name("function").or_else(|| node.child_by_field_name("name")).or_else(|| node.named_child(0));
            if let Some(name) = name.filter(|n| n.start_byte() >= part.start) {
                let name = &self.text[name.byte_range()];
                let name = ["self.", "this.", "Self::", "cls."].iter().find_map(|p| name.strip_prefix(p)).unwrap_or(name);
                let mut path = name.split([':', '.']).filter(|p| !p.is_empty());
                let ours = path.next().is_some_and(|p| self.known.contains(p)) && path.count() < 2;
                if ours && name.starts_with(|c: char| c.is_lowercase() || c == '_') && !name.contains(['(', '\n']) && !out.iter().any(|o| o == name) {
                    out.push(name.to_string());
                }
            }
        }
        children(node).into_iter().for_each(|c| self.calls(c, part, out));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A function of 30 lines, among other things, in each language.
    fn samples() -> Vec<(&'static str, String)> {
        let long = |line: &str| (1..=30).map(|n| format!("    {}\n", line.replace('N', &n.to_string()))).collect::<String>();
        vec![
            ("a.rs", format!("//! About.\nuse crate::net::fetch;\n\n/// Adds.\nfn long(a: u8) -> u8 {{\n    // Why it is long.\n{}    a\n}}\n\nfn short() {{}}\n", long("fetch(N);"))),
            ("a.py", format!("\"\"\"About.\"\"\"\nfrom net import fetch\n\n\ndef long(a):\n    \"\"\"Adds.\"\"\"\n    # Why it is long.\n{}    return a\n\n\ndef short():\n    pass\n", long("fetch(N)"))),
            ("a.ts", format!("// About.\nimport {{ fetch }} from \"./net\";\n\nexport const long = async (a: number) => {{\n    // Why it is long.\n{}    return a;\n}};\n\nfunction short() {{}}\n", long("fetch(N);"))),
            ("a.go", format!("// About.\npackage a\n\nfunc long(a int) int {{\n    // Why it is long.\n{}    return a\n}}\n\nfunc short() {{}}\n", long("fetch(N)"))),
            ("A.java", format!("// About.\nclass A {{\n  int long_(int a) {{\n    // Why it is long.\n{}    return a;\n  }}\n  void short_() {{}}\n}}\n", long("fetch(N);"))),
            ("a.kt", format!("// About.\nclass A {{\n  fun long(a: Int): Int {{\n    // Why it is long.\n{}    return a\n  }}\n  fun short() {{}}\n}}\n", long("fetch(N)"))),
            ("a.scala", format!("// About.\nobject A {{\n  def long(a: Int): Int = {{\n    // Why it is long.\n{}    a\n  }}\n  def short() = 1\n}}\n", long("fetch(N)"))),
            ("a.c", format!("// About.\nint long_(int a) {{\n    // Why it is long.\n{}    return a;\n}}\n\nvoid short_(void) {{}}\n", long("fetch(N);"))),
            ("a.cpp", format!("// About.\nnamespace a {{\nint long_(int a) {{\n    // Why it is long.\n{}    return a;\n}}\nvoid short_() {{}}\n}}\n", long("fetch(N);"))),
        ]
    }

    #[test]
    fn long_functions_are_shortened_in_every_language_and_the_rest_stays() {
        for (rel, text) in samples() {
            let short = shorten(rel, &text, &[]).unwrap_or_else(|| panic!("{rel} wasn't shortened"));
            for kept in ["About.", "long", "Why it is long.", "fetch(1)", "fetch(16)", "short"] {
                assert!(short.contains(kept), "{rel} lost {kept}:\n{short}");
            }
            assert!(short.contains("… 14 lines") && !short.contains("fetch(17)"), "{rel}:\n{short}");
            // What is left is still code, so it can be shortened or cut again.
            assert!(!parse(rel, &short).unwrap().root_node().has_error(), "{rel}:\n{short}");
        }
    }

    #[test]
    fn a_note_says_what_the_lines_left_out_call() {
        let (rel, text) = samples().remove(0);
        assert!(shorten(rel, &text, &[]).unwrap().contains("/* … 14 lines, calling fetch */"));
        let (rel, text) = samples().remove(1);
        assert!(shorten(rel, &text, &[]).unwrap().contains("# … 14 lines, calling fetch"));
    }

    #[test]
    fn what_should_stay_whole_does() {
        let long = |name: &str| format!("fn {name}() {{\n{}}}\n\n", "    step();\n".repeat(30));
        let text = long("a") + &long("b") + &long("c");
        let b = items("a.rs", &text, 1_000).unwrap().remove(1);
        let short = shorten("a.rs", &text, &[b]).unwrap();
        assert!(short.contains(long("b").trim()) && !short.contains(long("a").trim()) && !short.contains(long("c").trim()));
    }

    #[test]
    fn functions_inside_a_function_keep_their_names() {
        let inner = |name: &str| format!("  function {name}() {{\n{}  }}\n", "    step();\n".repeat(20));
        let text = format!("function panel() {{\n{}}}\n", ["draw", "load", "ask", "save"].map(inner).concat().repeat(6));
        let short = shorten("panel.js", &text, &[]).unwrap();
        assert_eq!(short.matches("function ").count(), 25);
        assert!(short.len() * 3 < text.len() * 2);
    }

    #[test]
    fn tests_are_reduced_to_their_names_and_licences_are_dropped() {
        let text = "# Copyright 2020 Someone\n# All rights reserved.\n\n# About.\ndef test_it_works():\n    a = 1\n    b = 2\n    assert a < b\n";
        assert_eq!(shorten("tests/test_a.py", text, &[]).unwrap(), "# About.\ndef test_it_works(): ...  # 3 lines\n");
        let text = "fn a() {}\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn it_works() {\n        a();\n        a();\n    }\n}\n";
        assert!(shorten("a.rs", text, &[]).unwrap().contains("fn it_works() { /* … 2 lines */ }"));
    }

    #[test]
    fn items_are_the_whole_text_and_never_split_a_function() {
        for (rel, text) in samples() {
            for most in [100, 100_000] {
                let items = items(rel, &text, most).unwrap();
                assert_eq!(items.iter().map(|r| &text[r.clone()]).collect::<String>(), text);
                let whole = items.iter().any(|r| text[r.clone()].contains("fetch(1)") && text[r.clone()].contains("fetch(30)"));
                assert!(whole, "{rel} was cut inside its function");
                assert!(most > 100 || items.len() > 1, "{rel}");
            }
        }
    }

    #[test]
    fn finds_what_a_file_defines() {
        for (rel, text) in samples() {
            let names = defined(rel, &text);
            assert!(names.iter().any(|n| n.starts_with("long")) && names.iter().any(|n| n.starts_with("short")), "{rel}: {names:?}");
            assert!(!names.iter().any(|n| n == "fetch"), "{rel}: {names:?}");
        }
        let text = "pub const MOST: usize = 1;\nstruct App { held: Mutex<u8> }\nimpl App {\n    fn open(&self) { let inner = 1; }\n}\nenum Read { Text }\n";
        assert_eq!(defined("a.rs", text), ["MOST", "App", "open", "Read", "Text"]);
    }

    #[test]
    fn what_is_not_code_is_left_alone() {
        assert!(defined("notes.md", "# Title").is_empty());
        assert!(shorten("notes.md", "# Title", &[]).is_none());
        assert!(shorten("a.rs", "fn a() {}\n", &[]).is_none());
        assert!(items("a.py", "}}}} not ((( python ]]] at all {{{{ ???? ;;;; <<<< >>>>", 100).is_none());
    }
}
