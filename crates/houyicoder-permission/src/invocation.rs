//! Argument roles for a shell program, so a scan of a command can tell a
//! search pattern from a file the command reads. A search pattern that spells
//! a marker such as .ssh reads no file, so the scan must not treat it as a
//! path, while a word the table cannot explain stays a path so a credential is
//! never missed. A small declarative table resolves each word to a role.

use crate::compound::shell_word_spans;

/// What a single command word does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OperandRole {
    /// A search pattern, inert text that names no file.
    Pattern,
    /// A value for an option that names no path, such as a count or a glob.
    OptionValue,
    /// A file or directory the command reads, or a program it runs.
    ReadPath,
    /// A word the table cannot classify. The scan treats it as a path.
    Unknown,
}

impl OperandRole {
    /// Whether a word with this role can name a path the scan must inspect.
    fn is_path(self) -> bool {
        matches!(self, OperandRole::ReadPath | OperandRole::Unknown)
    }
}

/// One option of a program and the role of the value it carries.
#[derive(Debug, Clone, Copy)]
pub(crate) struct OptionSpec {
    pub short: &'static [char],
    pub long: &'static [&'static str],
    pub value_role: OperandRole,
    pub allow_long_abbrev: bool,
    /// Whether the option supplies the search pattern, either inline as -e or
    /// from a file as -f. Either way no bare word is the pattern, so every
    /// positional stays a read path.
    pub supplies_pattern: bool,
}

/// The static argument shape of one program.
#[derive(Debug, Clone, Copy)]
pub(crate) struct CommandSpec {
    pub names: &'static [&'static str],
    /// Short letters that take no value, so a cluster may continue past them.
    pub bool_short: &'static str,
    /// Long options that take no value and never consume the next word.
    pub bool_long: &'static [&'static str],
    pub options: &'static [OptionSpec],
}

/// A parsed command, each word paired with its role. The program word keeps
/// its Unknown role, so an unusual program path stays inside the scan.
pub(crate) struct Invocation<'w> {
    entries: Vec<(&'w str, OperandRole)>,
}

impl<'w> Invocation<'w> {
    /// Resolve every word to a role. None means the words could not be
    /// classified with confidence, a redirect or an unmodeled option, so the
    /// caller must fall back to scanning the whole segment.
    pub(crate) fn parse(spec: &CommandSpec, words: &[&'w str]) -> Option<Self> {
        if words.is_empty() {
            return None;
        }
        let mut roles = vec![OperandRole::Unknown; words.len()];
        let mut positionals: Vec<usize> = Vec::new();
        let mut pattern_supplied = false;
        let mut options_open = true;
        let mut index = 1;
        while index < words.len() {
            let word = words[index];
            if is_redirect(word) {
                // A redirect target is a path, so keep it in the scan. A bare
                // operator takes the next word as its target.
                roles[index] = OperandRole::ReadPath;
                if redirect_opens_value(word) && index + 1 < words.len() {
                    roles[index + 1] = OperandRole::ReadPath;
                    index += 2;
                    continue;
                }
                index += 1;
                continue;
            }
            if options_open && word == "--" {
                options_open = false;
                roles[index] = OperandRole::OptionValue;
                index += 1;
                continue;
            }
            if options_open && word.starts_with("--") && word.len() > 2 {
                index = long_option(spec, words, index, &mut roles, &mut pattern_supplied);
                if index == usize::MAX {
                    return None;
                }
                continue;
            }
            if options_open && word.starts_with('-') && word.len() > 1 {
                index = short_cluster(spec, words, index, &mut roles, &mut pattern_supplied);
                if index == usize::MAX {
                    return None;
                }
                continue;
            }
            positionals.push(index);
            index += 1;
        }
        assign_positional(&positionals, &mut roles, pattern_supplied);
        Some(Invocation {
            entries: words.iter().copied().zip(roles).collect(),
        })
    }

    /// The texts of the words that can name a path the scan must inspect.
    pub(crate) fn path_operands(&self) -> impl Iterator<Item = &'w str> + '_ {
        self.entries
            .iter()
            .filter(|(_, role)| role.is_path())
            .map(|(word, _)| *word)
    }
}

/// Classify a long option word and return the index of the next word to read,
/// or usize::MAX when the option is not modeled.
fn long_option(
    spec: &CommandSpec,
    words: &[&str],
    index: usize,
    roles: &mut [OperandRole],
    pattern_supplied: &mut bool,
) -> usize {
    let body = &words[index][2..];
    let (name, attached) = match body.split_once('=') {
        Some((name, value)) => (name, Some(value)),
        None => (body, None),
    };
    if spec.bool_long.contains(&name) {
        roles[index] = OperandRole::OptionValue;
        return index + 1;
    }
    let Some(option) = match_long(spec, name) else {
        // An unmodeled long option shifts the operand positions, so the
        // confidence is gone and the caller falls back to the whole segment.
        return usize::MAX;
    };
    if attached.is_some() {
        roles[index] = option.value_role;
        *pattern_supplied |= option.supplies_pattern;
        return index + 1;
    }
    roles[index] = OperandRole::OptionValue;
    if index + 1 < words.len() {
        roles[index + 1] = option.value_role;
        *pattern_supplied |= option.supplies_pattern;
        index + 2
    } else {
        index + 1
    }
}

/// Classify a short option cluster and return the index of the next word, or
/// usize::MAX when a letter is not modeled.
fn short_cluster(
    spec: &CommandSpec,
    words: &[&str],
    index: usize,
    roles: &mut [OperandRole],
    pattern_supplied: &mut bool,
) -> usize {
    let cluster = &words[index][1..];
    roles[index] = OperandRole::OptionValue;
    for (offset, letter) in cluster.char_indices() {
        if spec.bool_short.contains(letter) {
            continue;
        }
        let Some(option) = match_short(spec, letter) else {
            return usize::MAX;
        };
        *pattern_supplied |= option.supplies_pattern;
        let rest = &cluster[offset + letter.len_utf8()..];
        if rest.is_empty() {
            // The value sits in the next word.
            if index + 1 < words.len() {
                roles[index + 1] = option.value_role;
                return index + 2;
            }
            return index + 1;
        }
        // The value is attached to the cluster tail.
        roles[index] = option.value_role;
        return index + 1;
    }
    index + 1
}

/// Assign roles to the bare words by the search rule. A search leads with its
/// pattern. When an option already supplied the pattern, either inline as -e or
/// from a file as -f, every word is a read path. Otherwise the first of two or
/// more words is the pattern and the rest are read paths, and a lone word stays
/// Unknown so a bare credential path is still seen rather than demoted to a
/// pattern.
fn assign_positional(positionals: &[usize], roles: &mut [OperandRole], pattern_supplied: bool) {
    if pattern_supplied {
        for &at in positionals {
            roles[at] = OperandRole::ReadPath;
        }
    } else if let [first, rest @ ..] = positionals {
        // Mask the leading pattern only when a path operand follows it. A lone
        // positional is the file, so masking it would hide the only target.
        if !rest.is_empty() {
            roles[*first] = OperandRole::Pattern;
            for &at in rest {
                roles[at] = OperandRole::ReadPath;
            }
        }
    }
}

/// Find the option a long name selects, exact first then a unique prefix when
/// the option allows it. An ambiguous prefix selects nothing.
fn match_long<'s>(spec: &'s CommandSpec, name: &str) -> Option<&'s OptionSpec> {
    if let Some(option) = spec.options.iter().find(|o| o.long.contains(&name)) {
        return Some(option);
    }
    let mut candidates = spec
        .options
        .iter()
        .filter(|o| o.allow_long_abbrev && o.long.iter().any(|l| l.starts_with(name)));
    let first = candidates.next()?;
    if candidates.next().is_some() {
        return None;
    }
    Some(first)
}

/// Find the option a short letter selects.
fn match_short(spec: &CommandSpec, letter: char) -> Option<&OptionSpec> {
    spec.options.iter().find(|o| o.short.contains(&letter))
}

/// Whether a word is a shell redirection. The operator may carry digits (a
/// file descriptor) and may have its target attached, as in 2>/dev/null.
fn is_redirect(word: &str) -> bool {
    let body = word.trim_start_matches(|c: char| c.is_ascii_digit());
    body.starts_with('>') || body.starts_with('<')
}

/// Whether a redirection word ends with its operator, so the next word is the
/// target. A word like >/dev/null or 2>&1 carries its target already.
fn redirect_opens_value(word: &str) -> bool {
    let body = word.trim_start_matches(|c: char| c.is_ascii_digit());
    !body.is_empty() && body.chars().all(|c| matches!(c, '>' | '<' | '&'))
}

/// The option table for the grep family. The search pattern comes from
/// -e/--regexp or from a file via -f/--file, and the file and program options
/// read paths from disk.
const GREP: CommandSpec = CommandSpec {
    names: &["grep", "egrep", "fgrep", "rg"],
    bool_short: "iIvVwWxXrRnHhoqLZlbcsuUzPFEG",
    bool_long: &[
        "line-number",
        "no-line-number",
        "heading",
        "no-heading",
        "smart-case",
        "no-smart-case",
        "hidden",
        "no-ignore",
        "binary",
        "color",
        "colour",
    ],
    options: &[
        OptionSpec {
            short: &['e'],
            long: &["regexp"],
            value_role: OperandRole::Pattern,
            allow_long_abbrev: true,
            supplies_pattern: true,
        },
        OptionSpec {
            short: &['f'],
            long: &["file"],
            value_role: OperandRole::ReadPath,
            allow_long_abbrev: true,
            supplies_pattern: true,
        },
        OptionSpec {
            short: &[],
            long: &["exclude-from", "pre-glob"],
            value_role: OperandRole::ReadPath,
            allow_long_abbrev: false,
            supplies_pattern: false,
        },
        OptionSpec {
            short: &[],
            long: &["pre"],
            value_role: OperandRole::ReadPath,
            allow_long_abbrev: false,
            supplies_pattern: false,
        },
        OptionSpec {
            short: &['A', 'B', 'C', 'm', 'g', 't', 'T', 'D', 'd', 'j'],
            long: &[
                "glob",
                "type",
                "type-not",
                "max-count",
                "max-depth",
                "max-filesize",
                "max-columns",
                "include",
                "exclude",
                "exclude-dir",
                "label",
                "threads",
            ],
            value_role: OperandRole::OptionValue,
            allow_long_abbrev: false,
            supplies_pattern: false,
        },
    ],
};

/// The command spec that describes a program, or None when the program has no
/// table and every word must be treated as a possible path.
pub(crate) fn command_spec(program: &str) -> Option<&'static CommandSpec> {
    if GREP.names.contains(&program) {
        Some(&GREP)
    } else {
        None
    }
}

/// The text a credential or protected-marker scan should inspect. A program
/// with a table contributes only its path operands, so a marker spelled inside
/// the pattern is not read as a target. An unmodeled program, or a segment
/// whose words could not be classified, contributes the whole segment.
pub(crate) fn scanned_paths(segment: &str) -> String {
    let words = shell_word_spans(segment);
    let Some(program) = words.first().map(|w| w.rsplit('/').next().unwrap_or(w)) else {
        return segment.to_string();
    };
    let Some(spec) = command_spec(program) else {
        return segment.to_string();
    };
    match Invocation::parse(spec, &words) {
        Some(invocation) => invocation.path_operands().collect::<Vec<_>>().join(" "),
        None => segment.to_string(),
    }
}

#[cfg(test)]
mod tests;
