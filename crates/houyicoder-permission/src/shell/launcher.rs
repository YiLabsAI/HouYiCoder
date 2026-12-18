//! Permission-side launcher helpers: the shared launcher table re-exported
//! from the api crate, plus the container, runner, and env split-string rules
//! that only the scan needs.

use houyicoder_api::shell::launcher::launcher_value_flags;

use super::{ShellCommand, decode_word, names_program, program_name, split_words_quote_aware};

pub(crate) use houyicoder_api::shell::launcher::is_launcher;
pub(super) use houyicoder_api::shell::launcher::{
    find_exec_argument_ranges, is_assignment_word, launcher_escalates, skip_options, wrapped_index,
    xargs_argument_index,
};

/// The command env's split-string option carries as one value.
///
/// The option is not a value env passes through: both env and the shell split
/// the text into words before running it, so those words are the command. The
/// returned count is how many words the launcher and its option occupy,
/// measured from the launcher word, and the vector is the command that
/// replaces them.
pub(super) fn split_string_value(words: &[String], index: usize) -> Option<(usize, Vec<String>)> {
    if !words[index].eq_ignore_ascii_case("env") {
        return None;
    }
    let env_flags = launcher_value_flags("env");
    let mut at = index + 1;
    while at < words.len() {
        let word = words[at].as_str();
        let (consumed, value) = if word == "-S" || word == "--split-string" {
            (at + 2 - index, words.get(at + 1)?.clone())
        } else if let Some(rest) = word.strip_prefix("--split-string=") {
            (at + 1 - index, rest.to_string())
        } else if word.starts_with('-') {
            at += if env_flags.contains(&word) { 2 } else { 1 };
            continue;
        } else {
            return None;
        };
        let split = split_words_quote_aware(&value)
            .into_iter()
            .map(|word| decode_word(&word))
            .collect();
        return Some((consumed, split));
    }
    None
}

/// The runtimes whose exec subcommand runs a command in a container.
const CONTAINER_RUNNERS: &[&str] = &["docker", "kubectl", "nerdctl", "podman"];

/// The exec options that consume the following word as their value.
const CONTAINER_EXEC_VALUE_FLAGS: &[&str] = &[
    "-c",
    "-e",
    "-n",
    "-u",
    "-w",
    "--attach",
    "--container",
    "--context",
    "--detach-keys",
    "--env",
    "--env-file",
    "--filename",
    "--kubeconfig",
    "--namespace",
    "--pod-running-timeout",
    "--request-timeout",
    "--user",
    "--workdir",
];

/// The index of the command a container runtime runs, when the invocation is
/// its exec subcommand: the runtime, the subcommand, its options, the
/// container or pod operand, and an optional separator.
pub(super) fn container_command_index(words: &[String], index: usize) -> Option<usize> {
    if !CONTAINER_RUNNERS
        .iter()
        .any(|runner| names_program(&words[index], runner))
    {
        return None;
    }
    if !words.get(index + 1)?.eq_ignore_ascii_case("exec") {
        return None;
    }
    let mut at = skip_options(words, index + 2, CONTAINER_EXEC_VALUE_FLAGS);
    // The container or pod the command runs in.
    at += 1;
    if words.get(at).is_some_and(|word| word == "--") {
        at += 1;
    }
    (at < words.len()).then_some(at)
}

/// The runner programs whose arguments are another command, and the
/// subcommand each runs it through when it needs one.
const RUNNERS: &[(&str, Option<&str>)] = &[
    ("bunx", None),
    ("deno", Some("run")),
    ("npx", None),
    ("pipx", Some("run")),
    ("pnpm", Some("dlx")),
    ("pnpm", Some("exec")),
    ("poetry", Some("run")),
    ("rye", Some("run")),
    ("uv", Some("run")),
    ("yarn", Some("dlx")),
    ("yarn", Some("exec")),
];

/// The parallel runner's options that consume the following word as their
/// value.
const PARALLEL_VALUE_FLAGS: &[&str] = &[
    "-j",
    "-n",
    "-N",
    "-a",
    "-S",
    "-P",
    "-C",
    "-I",
    "-L",
    "--arg-file",
    "--colsep",
    "--delay",
    "--env",
    "--joblog",
    "--jobs",
    "--max-args",
    "--max-lines",
    "--max-procs",
    "--replace",
    "--results",
    "--sshlogin",
    "--sshloginfile",
    "--timeout",
    "--tmpdir",
    "--workdir",
];

/// The command text a runner hands its arguments to, when the stage runs one.
/// The words are joined so the caller reads them as shell text; a runner that
/// needs a subcommand contributes only the words after it, and a runner given
/// nothing runs nothing.
pub(super) fn runner_command_text(command: &ShellCommand) -> Option<String> {
    let program = program_name(command.program()).to_ascii_lowercase();
    let words = command.args();
    let rest = if program == "parallel" {
        // The command sits between the runner's options and the argument
        // separator; words after the separator are data.
        let start = skip_options(words, 0, PARALLEL_VALUE_FLAGS);
        let end = words[start..]
            .iter()
            .position(|word| word == ":::" || word.starts_with(":::"))
            .map(|offset| start + offset)
            .unwrap_or(words.len());
        &words[start..end]
    } else {
        let (_, subcommand) = RUNNERS.iter().find(|(name, _)| *name == program)?;
        match subcommand {
            Some(sub) if words.first().is_some_and(|word| word == sub) => &words[1..],
            Some(_) => return None,
            None => words,
        }
    };
    (!rest.is_empty()).then(|| rest.join(" "))
}

/// The programs a stage runs in argument position: xargs runs the words after
/// its options, and find runs each of its exec actions.
pub(super) fn argument_programs(command: &ShellCommand) -> Vec<ShellCommand> {
    let mut out = Vec::new();
    let words = command.args();
    if command.runs("xargs")
        && let Some(start) = xargs_argument_index(words)
    {
        out.push(ShellCommand {
            words: words[start..].to_vec(),
            escalated: command.escalated.clone(),
        });
    }
    if command.runs("find") {
        for (start, end) in find_exec_argument_ranges(words) {
            out.push(ShellCommand {
                words: words[start..end].to_vec(),
                escalated: command.escalated.clone(),
            });
        }
    }
    out
}
