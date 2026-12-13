//! Read-only classification of a sed script. A sed only reads when every
//! command in its script prints: each edits the pattern or hold space and
//! writes its result to standard output, and none writes a file or runs a
//! command. The script is walked command by command, and a command the walk
//! does not recognise refuses the whole call, so a spelling the walk did not
//! anticipate fails closed to an ask rather than passing as a read.

/// Whether a sed call, with its already-decoded arguments, only prints.
///
/// A sed reads its script from an expression option or, when none is given,
/// from its first operand; every other operand is an input file. The in-place
/// and script-file options are refused outright, because the first writes its
/// input back and the second names a script this walk never reads.
pub(super) fn sed_reads_only(args: &[&str]) -> bool {
    let mut scripts: Vec<&str> = Vec::new();
    let mut operands: Vec<&str> = Vec::new();
    let mut saw_expression = false;
    let mut i = 0;
    while i < args.len() {
        let arg = args[i];
        i += 1;
        if arg == "--" {
            operands.extend_from_slice(&args[i..]);
            break;
        }
        if let Some(long) = arg.strip_prefix("--") {
            let (name, value) = match long.split_once('=') {
                Some((name, value)) => (name, Some(value)),
                None => (long, None),
            };
            match name {
                "in-place" | "file" => return false,
                "expression" => {
                    saw_expression = true;
                    match value {
                        Some(value) => scripts.push(value),
                        None => match args.get(i) {
                            Some(next) => {
                                scripts.push(next);
                                i += 1;
                            }
                            None => return false,
                        },
                    }
                }
                "line-length" => {
                    // This option takes a length. With the value in the same
                    // word (=80) the next word is still the script; without
                    // it the next word is the length, so consume it there to
                    // keep the script aligned.
                    if value.is_none() {
                        match args.get(i) {
                            Some(_) => i += 1,
                            None => return false,
                        }
                    }
                }
                // Boolean long options: each only tunes how sed reads or
                // prints, so none of them writes a file or runs a command.
                "quiet" | "silent" | "posix" | "debug" | "sandbox" | "separate" | "unbuffered"
                | "null-data" | "regexp-extended" | "binary" | "follow-symlinks" => {}
                _ => return false,
            }
            continue;
        }
        if let Some(cluster) = arg.strip_prefix('-') {
            if cluster.is_empty() {
                // A bare dash marks standard input and is an operand.
                operands.push(arg);
                continue;
            }
            // Any short cluster carrying i edits in place, and f reads the
            // script from a file this walk never sees.
            if cluster.contains('i') || cluster.contains('f') {
                return false;
            }
            if cluster == "e" {
                saw_expression = true;
                match args.get(i) {
                    Some(next) => {
                        scripts.push(next);
                        i += 1;
                    }
                    None => return false,
                }
                continue;
            }
            // A cluster carrying e among other letters (like -ne) names its
            // expression in a shape this walk does not model, so it refuses.
            if cluster.contains('e') {
                return false;
            }
            // Every short option here only tunes how sed reads or prints.
            // A letter outside this set names a behaviour the walk has not
            // modelled, so it refuses rather than passing an unknown shape.
            if !cluster
                .chars()
                .all(|c| matches!(c, 'n' | 'r' | 'E' | 'u' | 's' | 'z' | 'b'))
            {
                return false;
            }
            continue;
        }
        operands.push(arg);
    }
    if !saw_expression {
        // Without an expression option the first operand is the script.
        let mut operands = operands.into_iter();
        match operands.next() {
            Some(script) => scripts.push(script),
            None => return false,
        }
    }
    scripts.iter().all(|script| is_print_only_script(script))
}

/// Whether every command in one sed script prints.
fn is_print_only_script(script: &str) -> bool {
    let chars: Vec<char> = script.chars().collect();
    let mut i = 0;
    loop {
        i = skip_separators(&chars, i);
        if i >= chars.len() {
            return true;
        }
        if chars[i] == '#' {
            // A comment runs to the end of its line and has no effect.
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }
        i = match skip_address(&chars, i) {
            Some(next) => next,
            None => return false,
        };
        i = skip_space(&chars, i);
        if i < chars.len() && chars[i] == ',' {
            i = skip_space(&chars, i + 1);
            i = match skip_address(&chars, i) {
                Some(next) => next,
                None => return false,
            };
            i = skip_space(&chars, i);
        }
        while i < chars.len() && chars[i] == '!' {
            i = skip_space(&chars, i + 1);
        }
        let Some(&command) = chars.get(i) else {
            return false;
        };
        match command {
            's' | 'y' => {
                i = match skip_substitution(&chars, i) {
                    Some(next) => next,
                    None => return false,
                };
            }
            ':' | 'b' | 't' | 'T' => {
                // An optional label runs to the end of the command.
                i += 1;
                while i < chars.len() && !matches!(chars[i], ';' | '\n' | '}') {
                    i += 1;
                }
            }
            'p' | 'P' | 'd' | 'D' | 'n' | 'N' | 'h' | 'H' | 'g' | 'G' | 'x' | '=' | 'l' | 'q'
            | 'Q' | 'z' | 'F' | '{' | '}' => {
                i += 1;
                // l, q, and Q take an optional numeric argument.
                while i < chars.len() && chars[i].is_ascii_digit() {
                    i += 1;
                }
            }
            // A write command (w, W) or a run command (e), and anything the
            // walk does not model, refuses the call.
            _ => return false,
        }
    }
}

/// Skip whitespace and command separators between commands.
fn skip_separators(chars: &[char], mut i: usize) -> usize {
    while i < chars.len() && matches!(chars[i], ' ' | '\t' | ';' | '\n') {
        i += 1;
    }
    i
}

/// Skip horizontal whitespace between an address and its command.
fn skip_space(chars: &[char], mut i: usize) -> usize {
    while i < chars.len() && matches!(chars[i], ' ' | '\t') {
        i += 1;
    }
    i
}

/// Skip one address, or return the index unchanged when none starts here.
///
/// An address is a line number (optionally with a step), a last-line marker,
/// a relative offset, or a delimited regular expression. An unterminated
/// expression yields None so the caller refuses.
fn skip_address(chars: &[char], i: usize) -> Option<usize> {
    match chars.get(i)? {
        '0'..='9' => {
            let mut j = i;
            while j < chars.len() && chars[j].is_ascii_digit() {
                j += 1;
            }
            if j < chars.len() && chars[j] == '~' {
                j += 1;
                while j < chars.len() && chars[j].is_ascii_digit() {
                    j += 1;
                }
            }
            Some(j)
        }
        '$' => Some(i + 1),
        '+' | '~' => {
            let mut j = i + 1;
            while j < chars.len() && chars[j].is_ascii_digit() {
                j += 1;
            }
            Some(j)
        }
        '/' => scan_regex_to_delim(chars, i + 1, '/'),
        '\\' => {
            let delim = *chars.get(i + 1)?;
            // A bracket delimiter would be read as a class open by the regex
            // scan, closing the address in the wrong place; refuse it.
            if matches!(delim, '[' | ']') {
                return None;
            }
            scan_regex_to_delim(chars, i + 2, delim)
        }
        _ => Some(i),
    }
}

/// Scan from the given index up to the next unescaped delimiter and return
/// the index after it, or None when the delimiter never closes. This treats
/// every character literally beyond a backslash escape, which is what the
/// replacement of a substitution is: text, not a regular expression.
fn scan_to_delim(chars: &[char], from: usize, delim: char) -> Option<usize> {
    let mut i = from;
    while i < chars.len() {
        match chars[i] {
            '\n' => return None,
            '\\' => i += 2,
            c if c == delim => return Some(i + 1),
            _ => i += 1,
        }
    }
    None
}

/// Scan a regular expression up to the next delimiter that is outside a
/// bracket expression and not escaped, returning the index after it.
///
/// Inside [...] a delimiter is a literal member of the class, so the scan
/// must step over the whole class before it can see the delimiter again. The
/// class opens with [, optionally negated by ^, and a ] right after the open
/// is a literal member rather than the close. A POSIX class nested inside
/// ([: :], [. .], [= =]) is stepped over as a unit. A class that never closes,
/// or a nested class that never closes, yields None so the caller fails closed
/// rather than guessing where the delimiter sits.
fn scan_regex_to_delim(chars: &[char], from: usize, delim: char) -> Option<usize> {
    let mut i = from;
    while i < chars.len() {
        match chars[i] {
            '\n' => return None,
            '\\' => {
                // A backslash escapes the next character, which may be a
                // newline continuation, so both are stepped over together.
                i += 2;
            }
            '[' => {
                let mut j = i + 1;
                if j < chars.len() && chars[j] == '^' {
                    j += 1;
                }
                if j < chars.len() && chars[j] == ']' {
                    j += 1;
                }
                loop {
                    let &c = chars.get(j)?;
                    // Inside a class a backslash and a newline are read
                    // differently by different sed builds, so a class holding
                    // either fails closed rather than guessing the close.
                    if c == '\\' || c == '\n' {
                        return None;
                    }
                    if c == ']' {
                        break;
                    }
                    if c == '['
                        && let Some(&kind) = chars.get(j + 1)
                        && matches!(kind, ':' | '.' | '=')
                    {
                        let mut k = j + 2;
                        loop {
                            let &d = chars.get(k)?;
                            if d == kind && chars.get(k + 1) == Some(&']') {
                                break;
                            }
                            k += 1;
                        }
                        j = k + 2;
                        continue;
                    }
                    j += 1;
                }
                i = j + 1;
            }
            c if c == delim => return Some(i + 1),
            _ => i += 1,
        }
    }
    None
}

/// Skip a substitution or transliteration command. The delimiter that follows
/// the letter can be any character; the pattern and replacement both run to it,
/// and only the substitution carries flags, which must stay within the printing
/// set. A flag that runs a command (e) or writes a file (w, W) refuses the call.
fn skip_substitution(chars: &[char], start: usize) -> Option<usize> {
    let delim = *chars.get(start + 1)?;
    // A bracket cannot be a delimiter here: the pattern scan reads [ as the
    // open of a class, so a bracket delimiter would be consumed as a class
    // body and the pattern would close in the wrong place. Refuse it.
    if matches!(delim, '\\' | '\n' | ';' | '[' | ']') {
        return None;
    }
    let transliterate = chars[start] == 'y';
    // The substitution pattern is a regular expression, so a bracket class
    // holds its delimiter. The transliteration source is a literal character
    // list where a bracket has no meaning, so it scans like the replacement.
    let after_pattern = if transliterate {
        scan_to_delim(chars, start + 2, delim)?
    } else {
        scan_regex_to_delim(chars, start + 2, delim)?
    };
    let after_replacement = scan_to_delim(chars, after_pattern, delim)?;
    let mut i = after_replacement;
    let mut flags = String::new();
    while i < chars.len() && !matches!(chars[i], ';' | '\n' | '}') {
        flags.push(chars[i]);
        i += 1;
    }
    let flags = flags.trim();
    if transliterate {
        // The transliteration command carries no flags; text here is a form
        // this walk does not model.
        return if flags.is_empty() { Some(i) } else { None };
    }
    for flag in flags.chars() {
        match flag {
            'g' | 'p' | 'i' | 'I' | 'm' | 'M' | '0'..='9' | ' ' | '\t' => {}
            _ => return None,
        }
    }
    Some(i)
}

#[cfg(test)]
mod tests;
