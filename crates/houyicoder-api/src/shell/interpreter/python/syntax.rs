//! Token helpers for the Python analyzer: string prefixes, brace matching
//! inside format strings, and the small argument and import splitters.

use super::Token;

pub(super) fn is_triple_quote(chars: &[char], at: usize) -> bool {
    let quote = chars[at];
    chars.get(at + 1) == Some(&quote) && chars.get(at + 2) == Some(&quote)
}

pub(super) fn brace_expression(chars: &[char], start: usize) -> (String, usize) {
    let mut depth = 1i32;
    let mut index = start;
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
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return (chars[start..index].iter().collect(), index + 1);
                }
            }
            _ => {}
        }
        index += 1;
    }
    (chars[start..].iter().collect(), chars.len())
}

pub(super) fn split_commas<'a>(tokens: &[&'a Token]) -> Vec<Vec<&'a Token>> {
    let mut out = Vec::new();
    let mut current = Vec::new();
    let mut depth = 0i32;
    for token in tokens {
        match token {
            Token::Punct('(') | Token::Punct('[') | Token::Punct('{') => {
                depth += 1;
                current.push(*token);
            }
            Token::Punct(')') | Token::Punct(']') | Token::Punct('}') => {
                depth -= 1;
                current.push(*token);
            }
            Token::Punct(',') if depth == 0 => {
                out.push(current);
                current = Vec::new();
            }
            _ => current.push(*token),
        }
    }
    out.push(current);
    out
}

pub(super) fn parse_module_path(tokens: &[&Token]) -> String {
    let parts: Vec<&str> = tokens
        .iter()
        .filter_map(|token| match token {
            Token::Ident(word) => Some(word.as_str()),
            _ => None,
        })
        .collect();
    parts.join(".")
}

pub(super) fn parse_module_item(tokens: &[&Token]) -> Option<(String, Option<String>)> {
    let words: Vec<&str> = tokens
        .iter()
        .filter_map(|token| match token {
            Token::Ident(word) => Some(word.as_str()),
            _ => None,
        })
        .collect();
    if words.is_empty() {
        return None;
    }
    let mut module_parts = Vec::new();
    let mut alias = None;
    let mut index = 0;
    while index < words.len() {
        if words[index] == "as" {
            alias = words.get(index + 1).map(|word| word.to_string());
            break;
        }
        module_parts.push(words[index].to_string());
        index += 1;
    }
    Some((module_parts.join("."), alias))
}

pub(super) fn parse_import_name(tokens: &[&Token]) -> Option<(String, Option<String>)> {
    let mut name = None;
    let mut alias = None;
    let mut after_as = false;
    for token in tokens {
        match token {
            Token::Ident(word) if word == "as" => after_as = true,
            Token::Ident(word) if after_as => alias = Some(word.clone()),
            Token::Ident(word) if name.is_none() => name = Some(word.clone()),
            Token::Punct('*') if name.is_none() => name = Some("*".to_string()),
            _ => {}
        }
    }
    name.map(|name| (name, alias))
}

pub(super) fn split_token_args(tokens: &[Token]) -> Vec<Vec<Token>> {
    let mut out = Vec::new();
    let mut current = Vec::new();
    let mut depth = 0i32;
    for token in tokens {
        match token {
            Token::Punct('(') | Token::Punct('[') | Token::Punct('{') => {
                depth += 1;
                current.push(token.clone());
            }
            Token::Punct(')') | Token::Punct(']') | Token::Punct('}') => {
                depth -= 1;
                current.push(token.clone());
            }
            Token::Punct(',') if depth == 0 => {
                out.push(current);
                current = Vec::new();
            }
            _ => current.push(token.clone()),
        }
    }
    out.push(current);
    out
}

pub(super) fn keyword_argument(arg: &[Token]) -> Option<(String, Vec<Token>)> {
    let Token::Ident(keyword) = arg.first()? else {
        return None;
    };
    if arg.len() >= 2 && arg[1] == Token::Punct('=') {
        Some((keyword.clone(), arg[2..].to_vec()))
    } else {
        None
    }
}

pub(super) fn literal_segment(tokens: &[Token]) -> Option<String> {
    match tokens {
        [Token::Str(value)] => Some(value.clone()),
        _ => None,
    }
}
