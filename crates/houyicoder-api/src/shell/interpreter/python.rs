//! Deterministic Python code analysis.
//!
//! A small lexer separates identifiers, string literals, and punctuation so
//! module attributes, built-ins, and data are never confused. Every known
//! primitive records the effect it produces; string literals are data except
//! for the credential and protected path check.

use std::collections::HashMap;

use crate::sandbox::{names_credential_path, protected_path_hits};

use super::{CodeEffect, CodeFacts, record_command_text, record_command_words};
use syntax::{
    brace_expression, is_triple_quote, keyword_argument, literal_segment, parse_import_name,
    parse_module_item, parse_module_path, split_commas, split_token_args,
};
use tables::{
    READ_MODES, READ_ONLY_MODULES, READ_ONLY_OS_ATTRS, READ_ONLY_SYS_ATTRS, TEMPFILE_QUERY_ATTRS,
    TEMPFILE_WRITE_ATTRS, attribute_is_dynamic, bare_name_effect, module_effect, os_attr_effect,
};

mod syntax;
mod tables;

#[derive(Debug, Clone, PartialEq)]
enum Token {
    Ident(String),
    Str(String),
    Punct(char),
    Newline,
}

#[derive(Default)]
struct Analyzer {
    facts: CodeFacts,
    imports: HashMap<String, String>,
    depth: u8,
}

pub(super) fn analyze(code: &str) -> CodeFacts {
    let mut analyzer = Analyzer::default();
    analyzer.scan_code(code);
    analyzer.facts
}

impl Analyzer {
    fn scan_code(&mut self, code: &str) {
        if self.depth >= 8 {
            self.facts.record(
                CodeEffect::Unknown,
                "code nesting exceeds the analyzer limit",
            );
            return;
        }
        self.depth += 1;
        let tokens = self.tokenize(code);
        self.walk(&tokens);
        self.depth -= 1;
    }

    fn record(&mut self, effect: CodeEffect, detail: &str) {
        self.facts.record(effect, detail);
    }

    fn check_literal(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        let hits = protected_path_hits(text);
        if names_credential_path(text) || hits.control || hits.startup {
            self.record(
                CodeEffect::AccessesProtectedPath,
                "string literal names a credential or control path",
            );
        }
    }

    fn tokenize(&mut self, code: &str) -> Vec<Token> {
        let chars: Vec<char> = code.chars().collect();
        let mut tokens = Vec::new();
        let mut index = 0;
        while index < chars.len() {
            let c = chars[index];
            if c == '\n' {
                tokens.push(Token::Newline);
                index += 1;
            } else if c.is_whitespace() {
                index += 1;
            } else if c == '#' {
                while index < chars.len() && chars[index] != '\n' {
                    index += 1;
                }
            } else if c == '\\'
                && (chars.get(index + 1) == Some(&'\n')
                    || chars.get(index + 1) == Some(&'\r') && chars.get(index + 2) == Some(&'\n'))
            {
                index += if chars.get(index + 1) == Some(&'\n') {
                    2
                } else {
                    3
                };
            } else if c == '\'' || c == '"' {
                let (token, next) = self.lex_string(&chars, index, "");
                tokens.push(token);
                index = next;
            } else if c.is_alphabetic() || c == '_' {
                let start = index;
                while index < chars.len() && (chars[index].is_alphanumeric() || chars[index] == '_')
                {
                    index += 1;
                }
                let word: String = chars[start..index].iter().collect();
                if index < chars.len()
                    && (chars[index] == '\'' || chars[index] == '"')
                    && is_string_prefix(&word)
                {
                    let (token, next) = self.lex_string(&chars, index, &word);
                    tokens.push(token);
                    index = next;
                } else {
                    tokens.push(Token::Ident(word));
                }
            } else {
                tokens.push(Token::Punct(c));
                index += 1;
            }
        }
        tokens
    }

    fn lex_string(&mut self, chars: &[char], quote_at: usize, prefix: &str) -> (Token, usize) {
        let delimiter = if is_triple_quote(chars, quote_at) {
            3
        } else {
            1
        };
        let quote = chars[quote_at];
        let mut index = quote_at + delimiter;
        while index < chars.len() {
            if chars[index] == '\\' && index + 1 < chars.len() {
                index += 2;
                continue;
            }
            let closes = chars[index] == quote
                && (delimiter == 1
                    || (chars.get(index + 1) == Some(&quote)
                        && chars.get(index + 2) == Some(&quote)));
            if closes {
                break;
            }
            index += 1;
        }
        let content: String = chars[quote_at + delimiter..index.min(chars.len())]
            .iter()
            .collect();
        let next = (index + delimiter).min(chars.len());
        if prefix.contains(['f', 'F']) {
            let literal = self.lex_fstring(&content);
            return (Token::Str(literal), next);
        }
        self.check_literal(&content);
        (Token::Str(content), next)
    }

    fn lex_fstring(&mut self, content: &str) -> String {
        let chars: Vec<char> = content.chars().collect();
        let mut literal = String::new();
        let mut index = 0;
        while index < chars.len() {
            match chars[index] {
                '{' if chars.get(index + 1) == Some(&'{') => {
                    literal.push('{');
                    index += 2;
                }
                '}' if chars.get(index + 1) == Some(&'}') => {
                    literal.push('}');
                    index += 2;
                }
                '{' => {
                    let (expression, after) = brace_expression(&chars, index + 1);
                    self.analyze_expression(&expression);
                    index = after;
                }
                c => {
                    literal.push(c);
                    index += 1;
                }
            }
        }
        self.check_literal(&literal);
        literal
    }

    fn analyze_expression(&mut self, expression: &str) {
        let chars: Vec<char> = expression.chars().collect();
        let mut cut = chars.len();
        let mut index = 0;
        let mut depth = 0usize;
        let mut quote: Option<char> = None;
        while index < chars.len() {
            let c = chars[index];
            if let Some(active) = quote {
                if c == '\\' {
                    index += 2;
                    continue;
                }
                if c == active {
                    quote = None;
                }
                index += 1;
                continue;
            }
            match c {
                '\'' | '"' => quote = Some(c),
                '(' | '[' | '{' => depth += 1,
                ')' | ']' | '}' if depth > 0 => depth -= 1,
                '!' | ':' if depth == 0 => {
                    cut = index;
                    break;
                }
                _ => {}
            }
            index += 1;
        }
        let head: String = chars[..cut].iter().collect();
        self.scan_code(&head);
        let tail: String = chars[cut..].iter().collect();
        self.scan_nested_fields(&tail);
    }

    fn scan_nested_fields(&mut self, text: &str) {
        let chars: Vec<char> = text.chars().collect();
        let mut index = 0;
        while index < chars.len() {
            if chars[index] == '{' {
                let (inner, after) = brace_expression(&chars, index + 1);
                self.analyze_expression(&inner);
                index = after;
            } else {
                index += 1;
            }
        }
    }

    fn walk(&mut self, tokens: &[Token]) {
        let mut index = 0;
        while index < tokens.len() {
            let Token::Ident(name) = &tokens[index] else {
                index += 1;
                continue;
            };
            if index > 0 && tokens[index - 1] == Token::Punct('.') {
                index += 1;
                continue;
            }
            if name == "import" {
                index = self.parse_import(tokens, index + 1);
                continue;
            }
            if name == "from" {
                index = self.parse_from_import(tokens, index + 1);
                continue;
            }
            let mut chain = vec![name.clone()];
            let mut next = index + 1;
            while next + 1 < tokens.len() && tokens[next] == Token::Punct('.') {
                if let Token::Ident(attr) = &tokens[next + 1] {
                    chain.push(attr.clone());
                    next += 2;
                } else {
                    break;
                }
            }
            let call = next < tokens.len() && tokens[next] == Token::Punct('(');
            self.analyze_chain(&chain, call, tokens, next);
            index = next;
        }
    }

    fn statement_tokens<'a>(&self, tokens: &'a [Token], start: usize) -> (Vec<&'a Token>, usize) {
        let mut collected = Vec::new();
        let mut depth = 0i32;
        let mut index = start;
        while index < tokens.len() {
            match &tokens[index] {
                Token::Newline if depth == 0 => {
                    index += 1;
                    break;
                }
                Token::Punct(';') if depth == 0 => {
                    index += 1;
                    break;
                }
                Token::Punct('(') | Token::Punct('[') | Token::Punct('{') => {
                    depth += 1;
                    collected.push(&tokens[index]);
                }
                Token::Punct(')') | Token::Punct(']') | Token::Punct('}') => {
                    depth -= 1;
                    collected.push(&tokens[index]);
                }
                other => collected.push(other),
            }
            index += 1;
        }
        (collected, index)
    }

    fn parse_import(&mut self, tokens: &[Token], start: usize) -> usize {
        let (items, next) = self.statement_tokens(tokens, start);
        for item in split_commas(&items) {
            if let Some((module, alias)) = parse_module_item(&item) {
                self.import_module(&module, alias);
            }
        }
        next
    }

    fn parse_from_import(&mut self, tokens: &[Token], start: usize) -> usize {
        let (items, next) = self.statement_tokens(tokens, start);
        let Some(split) = items
            .iter()
            .position(|token| matches!(token, Token::Ident(word) if word == "import"))
        else {
            return next;
        };
        let module = parse_module_path(&items[..split]);
        let mut bound = Vec::new();
        for item in split_commas(&items[split + 1..]) {
            if let Some(parsed) = parse_import_name(&item) {
                bound.push(parsed);
            }
        }
        self.import_from(&module, &bound);
        next
    }

    fn import_module(&mut self, module: &str, alias: Option<String>) {
        let top = module.split('.').next().unwrap_or(module);
        let allowed = READ_ONLY_MODULES.contains(&top)
            && (top != "os" || module == "os" || module == "os.path");
        if !allowed {
            self.record_import(module);
        }
        let bound = alias.unwrap_or_else(|| top.to_string());
        let target = if top == "os" && module == "os.path" && bound == "os" {
            "os"
        } else {
            module
        };
        self.imports.insert(bound, target.to_string());
    }

    fn import_from(&mut self, module: &str, names: &[(String, Option<String>)]) {
        let top = module.split('.').next().unwrap_or(module);
        let readable = READ_ONLY_MODULES.contains(&top);
        let os_module = top == "os";
        if !readable || os_module && module != "os" && module != "os.path" {
            self.record_import(module);
        }
        for (name, alias) in names {
            if top == "tempfile" {
                if name != "*" && TEMPFILE_QUERY_ATTRS.contains(&name.as_str()) {
                    // A query attribute reads a path prefix without creating.
                } else if TEMPFILE_WRITE_ATTRS.contains(&name.as_str()) {
                    self.record(
                        CodeEffect::WritesFiles,
                        "tempfile import creates paths or files",
                    );
                } else {
                    self.record(
                        CodeEffect::Unknown,
                        "tempfile import name cannot be classified statically",
                    );
                }
            } else {
                let os_allowed = module == "os" && READ_ONLY_OS_ATTRS.contains(&name.as_str());
                let allowed = readable && (!os_module || module == "os.path" || os_allowed);
                if !allowed && os_module && module == "os" {
                    let effect = os_attr_effect(name);
                    self.record(effect, "module attribute spawns or writes");
                } else if !allowed && readable {
                    let effect = module_effect(module);
                    self.record(effect, "module is outside the read-only set");
                }
            }
            let bound = alias.clone().unwrap_or_else(|| name.clone());
            let qualified = if module.is_empty() {
                name.clone()
            } else {
                format!("{module}.{name}")
            };
            self.imports.insert(bound, qualified);
        }
    }

    fn record_import(&mut self, module: &str) {
        let effect = module_effect(module);
        self.record(effect, "module is outside the read-only set");
    }
}

impl Analyzer {
    fn analyze_chain(&mut self, chain: &[String], call: bool, tokens: &[Token], after: usize) {
        if let Some(mapped) = self.imports.get(&chain[0]) {
            let mut resolved: Vec<String> = mapped.split('.').map(str::to_string).collect();
            resolved.extend_from_slice(&chain[1..]);
            self.analyze_full_chain(&resolved, call, tokens, after);
            return;
        }
        if chain.len() == 1 && chain[0] == "open" {
            if call {
                self.analyze_open_call(tokens, after);
            } else {
                self.record(CodeEffect::WritesFiles, "open referenced without a call");
            }
            return;
        }
        self.analyze_full_chain(chain, call, tokens, after);
    }

    fn analyze_full_chain(&mut self, full: &[String], call: bool, tokens: &[Token], after: usize) {
        if full
            .iter()
            .skip(1)
            .any(|attr| attribute_is_dynamic(attr.as_str()))
        {
            self.record(
                CodeEffect::Unknown,
                "attribute reaches code or state this scan cannot follow",
            );
            return;
        }
        let top = full[0].as_str();
        if full.len() == 1 && top == "__import__" {
            if !call {
                self.record(CodeEffect::Unknown, "dynamic import reference");
                return;
            }
            match first_literal_argument(tokens, after) {
                Some(module) => {
                    self.import_module(&module, None);
                    if let Some((attr, attr_call, attr_after)) = attribute_after_call(tokens, after)
                    {
                        self.analyze_full_chain(&[module, attr], attr_call, tokens, attr_after);
                    }
                }
                None => self.record(
                    CodeEffect::Unknown,
                    "__import__ argument is not a literal module name",
                ),
            }
            return;
        }
        if top == "tempfile" {
            match full.get(1).map(String::as_str) {
                Some(name) if TEMPFILE_QUERY_ATTRS.contains(&name) => {}
                Some(name) if TEMPFILE_WRITE_ATTRS.contains(&name) => self.record(
                    CodeEffect::WritesFiles,
                    "tempfile call creates a temporary path or file",
                ),
                _ => self.record(
                    CodeEffect::Unknown,
                    "tempfile attribute cannot be classified",
                ),
            }
            return;
        }
        if top == "subprocess"
            && call
            && matches!(
                full.get(1).map(String::as_str),
                Some("run" | "Popen" | "check_output" | "call" | "check_call")
            )
            && let Some(command) = literal_command(tokens, after)
        {
            match command {
                LiteralCommand::Words(words) => {
                    let text = words.join(" ");
                    self.check_literal(&text);
                    record_command_words(&mut self.facts, &words);
                }
                LiteralCommand::Shell(text) => {
                    self.check_literal(&text);
                    record_command_text(&mut self.facts, &text);
                }
            }
        }
        let attr = full.get(1).map(String::as_str);
        if top == "os" {
            self.analyze_os(attr, call, tokens, after);
            return;
        }
        if top == "sys" {
            let permitted = attr.is_some_and(|name| READ_ONLY_SYS_ATTRS.contains(&name));
            if !permitted {
                self.record(CodeEffect::WritesFiles, "sys module reaches beyond reading");
            }
            return;
        }
        if top == "builtins" {
            self.analyze_builtins(attr, full.len(), call, tokens, after);
            return;
        }
        if !READ_ONLY_MODULES.contains(&top)
            && let Some(effect) = bare_name_effect(top)
        {
            self.record(effect, "module use has an effect outside reading");
        }
    }

    fn analyze_os(&mut self, attr: Option<&str>, call: bool, tokens: &[Token], after: usize) {
        match attr {
            Some("path") => {}
            Some(name) => {
                let effect = os_attr_effect(name);
                let detail = match effect {
                    CodeEffect::SpawnsProcess => "os module call spawns a process",
                    CodeEffect::SendsSignal => "os module call sends a signal",
                    _ => "os module call touches files or state",
                };
                self.record(effect, detail);
                // The system and popen calls hand their string to a shell, so
                // the literal argument is a command rather than plain data.
                if call
                    && matches!(name, "system" | "popen")
                    && let Some(command) = first_literal_argument(tokens, after)
                {
                    record_command_text(&mut self.facts, &command);
                }
            }
            None => self.record(CodeEffect::WritesFiles, "bare os module reference"),
        }
    }

    fn analyze_builtins(
        &mut self,
        attr: Option<&str>,
        length: usize,
        call: bool,
        tokens: &[Token],
        after: usize,
    ) {
        match attr {
            Some("open") if length == 2 && call => self.analyze_open_call(tokens, after),
            Some(name) => {
                if let Some(effect) = bare_name_effect(name) {
                    self.record(effect, "builtins attribute reaches code or a program");
                }
            }
            None => self.record(CodeEffect::WritesFiles, "bare builtins module reference"),
        }
    }

    fn analyze_open_call(&mut self, tokens: &[Token], open_at: usize) {
        let mut depth = 0i32;
        let mut end = tokens.len();
        for (offset, token) in tokens.iter().enumerate().skip(open_at) {
            match token {
                Token::Punct('(') => depth += 1,
                Token::Punct(')') => {
                    depth -= 1;
                    if depth == 0 {
                        end = offset;
                        break;
                    }
                }
                _ => {}
            }
        }
        let args = split_token_args(&tokens[open_at + 1..end.min(tokens.len())]);
        let mut positional = 0usize;
        let mut mode: Option<Option<String>> = None;
        let mut opaque_keyword = false;
        for arg in args {
            if let Some((keyword, value)) = keyword_argument(&arg) {
                match keyword.as_str() {
                    "mode" => mode = Some(literal_segment(&value)),
                    "encoding" | "errors" | "file" => {}
                    _ => opaque_keyword = true,
                }
                continue;
            }
            positional += 1;
            if positional == 2 {
                mode = Some(literal_segment(&arg));
            }
        }
        let reads = match mode {
            Some(Some(value)) => READ_MODES.contains(&value.as_str()),
            Some(None) => false,
            None => !opaque_keyword,
        };
        if reads {
            self.record(CodeEffect::ReadsFiles, "open call reads a file");
        } else {
            self.record(CodeEffect::WritesFiles, "open call opens for writing");
        }
    }
}

fn first_literal_argument(tokens: &[Token], open_at: usize) -> Option<String> {
    let args = call_arguments(tokens, open_at)?;
    literal_segment(args.first()?)
}

fn call_arguments(tokens: &[Token], open_at: usize) -> Option<Vec<Vec<Token>>> {
    let end = call_end_index(tokens, open_at)?;
    Some(split_token_args(&tokens[open_at + 1..end]))
}

fn call_end_index(tokens: &[Token], open_at: usize) -> Option<usize> {
    if tokens.get(open_at) != Some(&Token::Punct('(')) {
        return None;
    }
    let mut depth = 0i32;
    for (offset, token) in tokens.iter().enumerate().skip(open_at) {
        match token {
            Token::Punct('(') => depth += 1,
            Token::Punct(')') => {
                depth -= 1;
                if depth == 0 {
                    return Some(offset);
                }
            }
            _ => {}
        }
    }
    None
}

/// The attribute read from the result of a call, such as an import call
/// followed by an attribute access, with the call flag and open paren index.
fn attribute_after_call(tokens: &[Token], open_at: usize) -> Option<(String, bool, usize)> {
    let end = call_end_index(tokens, open_at)?;
    if tokens.get(end + 1) != Some(&Token::Punct('.')) {
        return None;
    }
    let Token::Ident(attr) = tokens.get(end + 2)? else {
        return None;
    };
    let call_at = end + 3;
    let call = tokens.get(call_at) == Some(&Token::Punct('('));
    Some((attr.clone(), call, call_at))
}

enum LiteralCommand {
    Shell(String),
    Words(Vec<String>),
}

/// The literal command a subprocess call hands to its program, when its first
/// positional argument is a string literal or a list of string literals. A
/// dynamic later element ends the list but keeps the literal program word
/// collected before it.
fn literal_command(tokens: &[Token], open_at: usize) -> Option<LiteralCommand> {
    let args = call_arguments(tokens, open_at)?;
    let mut first = None;
    for arg in &args {
        if let Some((keyword, value)) = keyword_argument(arg) {
            if keyword == "args" {
                first = Some(value);
                break;
            }
            continue;
        }
        first = Some(arg.clone());
        break;
    }
    let first = first?;
    match first.as_slice() {
        [Token::Str(text)] if !text.trim().is_empty() => Some(LiteralCommand::Shell(text.clone())),
        [Token::Punct('['), inner @ .., Token::Punct(']')] => {
            let mut words = Vec::new();
            for arg in split_token_args(inner) {
                let Some(word) = literal_segment(&arg) else {
                    break;
                };
                words.push(word);
            }
            (!words.is_empty()).then_some(LiteralCommand::Words(words))
        }
        _ => None,
    }
}

fn is_string_prefix(word: &str) -> bool {
    !word.is_empty()
        && word.len() <= 2
        && word
            .chars()
            .all(|c| matches!(c, 'r' | 'R' | 'b' | 'B' | 'u' | 'U' | 'f' | 'F'))
}
